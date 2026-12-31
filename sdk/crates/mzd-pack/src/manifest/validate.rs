// SPDX-License-Identifier: GPL-3.0-or-later
//! Fail-closed field validators for `mzd-guest.toml` and `mzd-kit.lock`.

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
    if raw.starts_with('/') || raw.contains('\\') || raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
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

pub(super) fn validate_install_tip(raw: &str) -> Result<String, PackManifestError> {
    let tip = raw.trim();
    if tip.is_empty() {
        return Err(PackManifestError(
            "`install_tips` entries must be non-empty".to_string(),
        ));
    }
    if tip.len() > MAX_INSTALL_TIP_BYTES {
        return Err(PackManifestError(format!(
            "`install_tips` entry exceeds {MAX_INSTALL_TIP_BYTES} bytes ({} bytes): `{tip}`",
            tip.len()
        )));
    }
    if !tip.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        return Err(PackManifestError(format!(
            "`install_tips` entry must be printable ASCII (0x20..=0x7E): `{tip}`"
        )));
    }
    Ok(tip.to_string())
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
