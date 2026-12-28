// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-dependency TOML scalar lexers & string quoter for `cmu-boot.toml` schema v1.

use super::ManifestError;
use crate::sha256::Digest;

/// Strip `#` comment outside single/double-quoted TOML strings.
pub(super) fn strip_comment(line: &str, line_no: usize) -> Result<&str, ManifestError> {
    let bytes = line.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;

    for (i, &b) in bytes.iter().enumerate() {
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'#' => return Ok(&line[..i]),
                _ => {}
            }
        }
    }

    if in_double || in_single {
        return Err(ManifestError::Syntax {
            line: line_no,
            reason: "unterminated string literal".to_string(),
        });
    }
    Ok(line)
}

pub(super) fn parse_string(
    val: &str,
    line_no: usize,
    field: &str,
) -> Result<String, ManifestError> {
    if val.starts_with('"') {
        if val.len() < 2 || !val.ends_with('"') {
            return Err(ManifestError::Syntax {
                line: line_no,
                reason: format!("unterminated basic string for `{field}`"),
            });
        }
        let inner = &val[1..val.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                let Some(esc) = chars.next() else {
                    return Err(ManifestError::Syntax {
                        line: line_no,
                        reason: format!("trailing backslash in `{field}`"),
                    });
                };
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000c}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => out.push(take_hex_unicode(&mut chars, 4, line_no, field)?),
                    'U' => out.push(take_hex_unicode(&mut chars, 8, line_no, field)?),
                    other => {
                        return Err(ManifestError::Syntax {
                            line: line_no,
                            reason: format!("invalid escape `\\{other}` in `{field}`"),
                        });
                    }
                }
            } else if c == '"' {
                return Err(ManifestError::Syntax {
                    line: line_no,
                    reason: format!("unexpected trailing characters after string in `{field}`"),
                });
            } else if (c as u32) < 0x20 && c != '\t' {
                return Err(ManifestError::Syntax {
                    line: line_no,
                    reason: format!("unescaped control character in `{field}`"),
                });
            } else {
                out.push(c);
            }
        }
        Ok(out)
    } else if val.starts_with('\'') {
        if val.len() < 2 || !val.ends_with('\'') {
            return Err(ManifestError::Syntax {
                line: line_no,
                reason: format!("unterminated literal string for `{field}`"),
            });
        }
        let inner = &val[1..val.len() - 1];
        if inner.contains('\'') {
            return Err(ManifestError::Syntax {
                line: line_no,
                reason: format!("unexpected trailing characters after literal string in `{field}`"),
            });
        }
        if inner.chars().any(|c| (c as u32) < 0x20 && c != '\t') {
            return Err(ManifestError::Syntax {
                line: line_no,
                reason: format!("unescaped control character in literal string `{field}`"),
            });
        }
        Ok(inner.to_string())
    } else {
        Err(ManifestError::InvalidValue {
            field: field.to_string(),
            reason: format!("expected quoted string on line {line_no}"),
        })
    }
}

fn take_hex_unicode(
    chars: &mut std::str::Chars<'_>,
    digits: usize,
    line_no: usize,
    field: &str,
) -> Result<char, ManifestError> {
    let mut hex = String::with_capacity(digits);
    for _ in 0..digits {
        match chars.next() {
            Some(c) if c.is_ascii_hexdigit() => hex.push(c),
            _ => {
                return Err(ManifestError::Syntax {
                    line: line_no,
                    reason: format!("invalid unicode escape in `{field}`"),
                });
            }
        }
    }
    let cp = u32::from_str_radix(&hex, 16).map_err(|_| ManifestError::Syntax {
        line: line_no,
        reason: format!("invalid unicode scalar in `{field}`"),
    })?;
    char::from_u32(cp).ok_or_else(|| ManifestError::Syntax {
        line: line_no,
        reason: format!("invalid unicode scalar U+{cp:04X} in `{field}`"),
    })
}

pub(super) fn parse_digest_field(
    val: &str,
    line_no: usize,
    field: &str,
) -> Result<Digest, ManifestError> {
    let s = parse_string(val, line_no, field)?;
    Digest::from_hex(&s).map_err(|source| ManifestError::InvalidDigest {
        field: field.to_string(),
        source,
    })
}

pub(super) fn parse_u32(val: &str, line_no: usize, field: &str) -> Result<u32, ManifestError> {
    if val.is_empty()
        || val.starts_with('_')
        || val.ends_with('_')
        || val.contains("__")
        || (val.starts_with('0') && val.len() > 1)
    {
        return Err(ManifestError::InvalidValue {
            field: field.to_string(),
            reason: format!("invalid unsigned integer {val:?} on line {line_no}"),
        });
    }
    let clean: String = val.chars().filter(|&c| c != '_').collect();
    if !clean.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ManifestError::InvalidValue {
            field: field.to_string(),
            reason: format!("invalid unsigned integer {val:?} on line {line_no}"),
        });
    }
    clean
        .parse::<u32>()
        .map_err(|_| ManifestError::InvalidValue {
            field: field.to_string(),
            reason: format!("integer overflow in {val:?} on line {line_no}"),
        })
}

pub(super) fn parse_bool(val: &str, line_no: usize, field: &str) -> Result<bool, ManifestError> {
    match val {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(ManifestError::InvalidValue {
            field: field.to_string(),
            reason: format!("expected boolean `true` or `false` on line {line_no}, got {val:?}"),
        }),
    }
}

pub(super) fn toml_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{007f}' => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
