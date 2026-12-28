// SPDX-License-Identifier: GPL-3.0-or-later
//! Fail-closed field validators and zero-dependency TOML tokenizers for `mzd-pack`.

use super::{MAX_GUEST_ID_LEN, MAX_INSTALL_TIP_BYTES, PackManifestError};
use std::path::{Component, Path, PathBuf};

fn is_fat32_reserved_name(name: &str) -> bool {
    matches!(
        name,
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    )
}

/// Validate a guest application identifier (`[a-z0-9][a-z0-9_-]{0,41}`, non-reserved).
pub fn validate_guest_id(id: &str) -> Result<(), PackManifestError> {
    let bytes = id.as_bytes();
    if bytes.is_empty()
        || bytes.len() > MAX_GUEST_ID_LEN
        || !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        || !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
    {
        return Err(PackManifestError(format!(
            "invalid guest id `{id}` (expected 1..={MAX_GUEST_ID_LEN} lowercase [a-z0-9][a-z0-9_-]*)"
        )));
    }
    if is_fat32_reserved_name(id) {
        return Err(PackManifestError(format!(
            "invalid guest id `{id}` (reserved FAT32 device name)"
        )));
    }
    Ok(())
}

/// Validate a clean relative POSIX path (no leading `/`, no `..`, no `\`, no control chars).
pub fn validate_rel_path(raw: &str, key: &str) -> Result<PathBuf, PackManifestError> {
    if raw.is_empty() || raw.len() > 256 {
        return Err(PackManifestError(format!(
            "invalid relative path length for `{key}`"
        )));
    }
    if raw.starts_with('/') || raw.contains('\\') || raw.contains('\0') {
        return Err(PackManifestError(format!(
            "`{key}` must be a clean relative POSIX path: `{raw}`"
        )));
    }
    let path = Path::new(raw);
    let mut comps = 0usize;
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| {
                    PackManifestError(format!("non-UTF-8 path segment in `{key}`"))
                })?;
                if s.is_empty() || s == "." || s == ".." {
                    return Err(PackManifestError(format!(
                        "traversal segment forbidden in `{key}`"
                    )));
                }
                comps += 1;
            }
            _ => {
                return Err(PackManifestError(format!(
                    "traversal or root component forbidden in `{key}`"
                )));
            }
        }
    }
    if comps == 0 {
        return Err(PackManifestError(format!("empty path for `{key}`")));
    }
    Ok(path.to_path_buf())
}

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

pub(super) fn parse_quoted(
    val: &str,
    line_no: usize,
    key: &str,
) -> Result<String, PackManifestError> {
    let t = val.trim();
    if t.len() < 2 || !t.starts_with('"') || !t.ends_with('"') {
        return Err(PackManifestError(format!(
            "line {line_no}: expected quoted string for `{key}`"
        )));
    }
    let inner = &t[1..t.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    return Err(PackManifestError(format!(
                        "line {line_no}: unsupported escape '\\{other}' in `{key}`"
                    )));
                }
                None => {
                    return Err(PackManifestError(format!(
                        "line {line_no}: trailing backslash in `{key}`"
                    )));
                }
            }
        } else if (c as u32) < 0x20 || c as u32 == 0x7f {
            return Err(PackManifestError(format!(
                "line {line_no}: control character forbidden in `{key}`"
            )));
        } else {
            out.push(c);
        }
    }
    Ok(out)
}

pub(super) fn parse_string_array(
    val: &str,
    line_no: usize,
    key: &str,
) -> Result<Vec<String>, PackManifestError> {
    let t = val.trim();
    if !t.starts_with('[') || !t.ends_with(']') {
        return Err(PackManifestError(format!(
            "line {line_no}: expected array `[...]` for `{key}`"
        )));
    }
    let inner = t[1..t.len() - 1].trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => {
                cur.push(ch);
                escaped = true;
            }
            '"' => {
                in_quotes = !in_quotes;
                cur.push(ch);
            }
            ',' if !in_quotes => {
                let s = cur.trim();
                if !s.is_empty() {
                    items.push(parse_quoted(s, line_no, key)?);
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    if in_quotes {
        return Err(PackManifestError(format!(
            "line {line_no}: unterminated string in `{key}`"
        )));
    }
    let tail = cur.trim();
    if !tail.is_empty() {
        items.push(parse_quoted(tail, line_no, key)?);
    }
    Ok(items)
}

pub(super) fn validate_install_tip(raw: &str, line_no: usize) -> Result<String, PackManifestError> {
    let tip = raw.trim();
    if tip.is_empty() {
        return Err(PackManifestError(format!(
            "line {line_no}: `install_tips` entries must be non-empty"
        )));
    }
    if tip.len() > MAX_INSTALL_TIP_BYTES {
        return Err(PackManifestError(format!(
            "line {line_no}: `install_tips` entry exceeds {MAX_INSTALL_TIP_BYTES} bytes ({} bytes): `{tip}`",
            tip.len()
        )));
    }
    if !tip.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        return Err(PackManifestError(format!(
            "line {line_no}: `install_tips` entry must be printable ASCII (0x20..=0x7E): `{tip}`"
        )));
    }
    Ok(tip.to_string())
}

/// Join multi-line TOML array assignments (`key = [\n  "a",\n  "b",\n]`) into logical lines while
/// preserving exact starting line numbers and failing loudly on unterminated `[` brackets.
pub(super) fn collect_toml_logical_lines(
    text: &str,
) -> Result<Vec<(usize, String)>, PackManifestError> {
    let mut out: Vec<(usize, String)> = Vec::new();
    let mut pending_start: Option<usize> = None;
    let mut pending_buf = String::new();
    let mut bracket_depth: i32 = 0;

    let update_bracket_depth = |s: &str, depth: &mut i32| {
        let mut in_quotes = false;
        let mut escaped = false;
        for ch in s.chars() {
            if escaped {
                escaped = false;
                continue;
            }
            match ch {
                '\\' if in_quotes => escaped = true,
                '"' => in_quotes = !in_quotes,
                '[' if !in_quotes => *depth += 1,
                ']' if !in_quotes => *depth -= 1,
                _ => {}
            }
        }
    };

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if pending_start.is_some() {
            pending_buf.push(' ');
            pending_buf.push_str(line);
            update_bracket_depth(line, &mut bracket_depth);
            if bracket_depth <= 0 {
                let start = pending_start.take().unwrap_or(line_no);
                out.push((start, std::mem::take(&mut pending_buf)));
                bracket_depth = 0;
            }
            continue;
        }
        if !line.starts_with('[')
            && let Some((_, val)) = line.split_once('=')
            && val.trim_start().starts_with('[')
        {
            let mut depth = 0i32;
            update_bracket_depth(val, &mut depth);
            if depth > 0 {
                pending_start = Some(line_no);
                pending_buf.push_str(line);
                bracket_depth = depth;
                continue;
            }
        }
        out.push((line_no, line.to_string()));
    }

    if let Some(start) = pending_start {
        return Err(PackManifestError(format!(
            "line {start}: unterminated multi-line array `[...]` in mzd-guest.toml"
        )));
    }
    Ok(out)
}

pub(super) fn validate_arg_token(arg: &str) -> Result<(), PackManifestError> {
    if arg.is_empty() || arg.len() > 256 {
        return Err(PackManifestError(
            "guest arg must be 1..=256 bytes".to_string(),
        ));
    }
    if arg
        .bytes()
        .any(|b| b < 0x20 || b == 0x7f || b == b'\'' || b == b'\n' || b == b'\r')
    {
        return Err(PackManifestError(format!(
            "guest arg contains forbidden control or quote byte: `{arg}`"
        )));
    }
    Ok(())
}

/// Validate extra kernel cmdline tokens (rejects production bench/telnet/mock-GPS flags by default).
pub fn validate_cmdline_extra(raw: &str, allow_bench: bool) -> Result<(), PackManifestError> {
    if raw.len() > 512 {
        return Err(PackManifestError(
            "cmdline_extra exceeds 512 bytes".to_string(),
        ));
    }
    if raw
        .bytes()
        .any(|b| b < 0x20 || b == 0x7f || b == b'"' || b == b'\'')
    {
        return Err(PackManifestError(
            "cmdline_extra contains forbidden control or quote characters".to_string(),
        ));
    }
    if !allow_bench {
        for tok in raw.split_whitespace() {
            if matches!(
                tok,
                "mzd.bench=1"
                    | "mzd.telnet=1"
                    | "greenlight.bench=1"
                    | "greenlight.bench_overlay=1"
                    | "greenlight.telnet=1"
            ) {
                return Err(PackManifestError(format!(
                    "production cmdline_extra forbids bench/telnet token `{tok}`"
                )));
            }
        }
    }
    Ok(())
}

/// Validate `entrypoint`: either a clean relative path (`hello-cmu`, `bin/app`) or a canonical
/// target install path under `/usr/bin/` or `/bin/` restricted strictly to POSIX-safe filename
/// characters `[A-Za-z0-9._/-]` (zero whitespace, quotes, control chars, `..`, or shell metachars).
pub fn validate_entrypoint_path(raw: &str) -> Result<PathBuf, PackManifestError> {
    if raw.is_empty()
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
    {
        return Err(PackManifestError(format!(
            "entrypoint `{raw}` contains forbidden characters (allowed: [A-Za-z0-9._/-])"
        )));
    }
    if let Some(rest) = raw.strip_prefix("/usr/bin/") {
        let rel = validate_rel_path(rest, "entrypoint")?;
        return Ok(Path::new("/usr/bin").join(rel));
    }
    if let Some(rest) = raw.strip_prefix("/bin/") {
        let rel = validate_rel_path(rest, "entrypoint")?;
        return Ok(Path::new("/bin").join(rel));
    }
    validate_rel_path(raw, "entrypoint")
}

pub(super) fn parse_bool(val: &str, line_no: usize, key: &str) -> Result<bool, PackManifestError> {
    match val.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(PackManifestError(format!(
            "line {line_no}: expected boolean `true`/`false` for `{key}`"
        ))),
    }
}
