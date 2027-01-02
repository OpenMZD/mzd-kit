// SPDX-License-Identifier: GPL-3.0-or-later
//! Non-blocking BlueZ 5 D-Bus worker & systemic OS Bluetooth adapter name resolution for `mzdd`.
//!
//! Adapter name resolution priority (NEVER `"Mazda mzd-kit"`):
//! 1. CLI `--bt-name <STR>` or env `MZD_BT_NAME`
//! 2. `/etc/mzd/bt-name` (trimmed single line, regular non-symlink)
//! 3. Derived from installed Guest OS name (`MZD_INSTALLED_OS_NAME` -> `/etc/mzd/os-name` ->
//!    `/etc/mzd/guest.toml` `[guest] name`): strips trailing semver & trailing `" OS"`, keeps
//!    existing `"Mazda "` prefix verbatim or formats `"Mazda <BaseName>"` (so Greenlight OS ->
//!    `"Mazda Greenlight"`, Hello CMU -> `"Mazda Hello CMU"`, and any 3rd-party OS ->
//!    `"Mazda <Name>"`).
//! 4. Fallback: `"Mazda Connect"`.

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(test)]
mod tests;

use mzdd_core::engine::DEFAULT_BT_ADAPTER_NAME;
use std::path::Path;

pub const BT_NAME_FILE: &str = "/etc/mzd/bt-name";
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const RUNTIME_BT_NAME_FILE: &str = "/run/mzd-init/bt-name";
pub const OS_NAME_FILE: &str = "/etc/mzd/os-name";
pub const GUEST_TOML_FILE: &str = "/etc/mzd/guest.toml";
const MAX_BT_ADAPTER_NAME_BYTES: usize = 64;

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
static EXPORT_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn is_regular_non_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false)
}

fn read_regular_file(path: &Path) -> Option<String> {
    if !is_regular_non_symlink(path) {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn sanitize_single_line(raw: &str) -> Option<String> {
    let first = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut out = String::with_capacity(first.len().min(MAX_BT_ADAPTER_NAME_BYTES));
    let mut prev_space = false;
    for ch in first.chars() {
        if ch.is_control() {
            continue;
        }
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
    let trimmed = out.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(truncate_utf8(trimmed, MAX_BT_ADAPTER_NAME_BYTES).to_string())
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].trim_end()
}

/// Extract `[guest]` -> `<field> = "..."` from `/etc/mzd/guest.toml` without `serde` or `toml`.
pub(crate) fn parse_guest_toml_field(raw: &str, field: &str) -> Option<String> {
    let mut in_guest = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            let header = trimmed.split('#').next().unwrap_or("").trim();
            in_guest = header == "[guest]";
            continue;
        }
        if !in_guest {
            continue;
        }
        let Some((key, val)) = trimmed.split_once('=') else {
            continue;
        };
        if key.trim() != field {
            continue;
        }
        let val = val.trim();
        let extracted = if let Some(rest) = val.strip_prefix('"') {
            let mut s = String::new();
            let mut escaped = false;
            for ch in rest.chars() {
                if escaped {
                    s.push(ch);
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    break;
                } else {
                    s.push(ch);
                }
            }
            s
        } else if let Some(rest) = val.strip_prefix('\'') {
            rest.split('\'').next().unwrap_or("").to_string()
        } else {
            val.split('#').next().unwrap_or("").trim().to_string()
        };
        if let Some(clean) = sanitize_single_line(&extracted) {
            return Some(clean);
        }
    }
    None
}

/// Extract `[guest]` -> `name = "..."` from `/etc/mzd/guest.toml` without `serde` or `toml`.
pub fn parse_guest_toml_name(raw: &str) -> Option<String> {
    parse_guest_toml_field(raw, "name")
}

fn is_semver_token(tok: &str) -> bool {
    let core = tok
        .strip_prefix('v')
        .or_else(|| tok.strip_prefix('V'))
        .unwrap_or(tok);
    let mut parts = core.split('.');
    let Some(major) = parts.next() else {
        return false;
    };
    let Some(minor_rest) = parts.next() else {
        return false;
    };
    if major.is_empty() || !major.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let minor_digits: String = minor_rest
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    !minor_digits.is_empty()
}

/// Derive a clean Bluetooth adapter name from an installed OS name:
/// - Strips trailing semver token(s) (`"Greenlight 2.0.0"` -> `"Greenlight"`).
/// - Strips a trailing `" OS"` suffix when preceded by a non-empty base name
///   (`"Greenlight OS"` -> `"Greenlight"`, while `"Hello CMU"` stays `"Hello CMU"`).
/// - Preserves an existing `"Mazda "` prefix verbatim; otherwise prefixes `"Mazda "`.
pub fn derive_bt_name_from_os_name(raw: &str) -> Option<String> {
    let clean = sanitize_single_line(raw)?;
    let mut tokens: Vec<&str> = clean.split_whitespace().collect();
    while tokens.len() > 1 && is_semver_token(tokens[tokens.len() - 1]) {
        tokens.pop();
    }
    if tokens.len() > 1 && tokens[tokens.len() - 1].eq_ignore_ascii_case("os") {
        tokens.pop();
    }
    let base = tokens.join(" ");
    let base = base.trim();
    if base.is_empty() || base.eq_ignore_ascii_case("mazda") {
        return None;
    }
    let full = if base.len() >= 6 && base[..6].eq_ignore_ascii_case("mazda ") {
        format!("Mazda {}", base[6..].trim())
    } else {
        format!("Mazda {base}")
    };
    Some(truncate_utf8(&full, MAX_BT_ADAPTER_NAME_BYTES).to_string())
}

/// Deterministic, testable systemic Bluetooth adapter name resolver.
pub fn resolve_bt_adapter_name_from_sources(
    cli_override: Option<&str>,
    env_bt_name: Option<&str>,
    bt_name_file: &Path,
    env_os_name: Option<&str>,
    os_name_file: &Path,
    guest_toml_file: &Path,
) -> String {
    if let Some(name) = cli_override.and_then(sanitize_single_line) {
        return name;
    }
    if let Some(name) = env_bt_name.and_then(sanitize_single_line) {
        return name;
    }
    if let Some(raw) = read_regular_file(bt_name_file) {
        if let Some(name) = sanitize_single_line(&raw) {
            return name;
        }
    }
    let os_candidate = env_os_name
        .and_then(sanitize_single_line)
        .or_else(|| read_regular_file(os_name_file).and_then(|raw| sanitize_single_line(&raw)))
        .or_else(|| read_regular_file(guest_toml_file).and_then(|raw| parse_guest_toml_name(&raw)));
    if let Some(derived) = os_candidate
        .as_deref()
        .and_then(derive_bt_name_from_os_name)
    {
        return derived;
    }
    DEFAULT_BT_ADAPTER_NAME.to_string()
}

/// Resolve the Bluetooth adapter name using standard `mzdd` priority order.
pub fn resolve_bt_adapter_name(cli_override: Option<&str>) -> String {
    let env_bt = std::env::var("MZD_BT_NAME").ok();
    let env_os = std::env::var("MZD_INSTALLED_OS_NAME").ok();
    resolve_bt_adapter_name_from_sources(
        cli_override,
        env_bt.as_deref(),
        Path::new(BT_NAME_FILE),
        env_os.as_deref(),
        Path::new(OS_NAME_FILE),
        Path::new(GUEST_TOML_FILE),
    )
}

/// Atomically export the canonical resolved Bluetooth adapter name (`tmp -> fsync -> chmod 0644 ->
/// rename -> dir fsync`, rejecting symlinked parent or target via `O_NOFOLLOW`) so optional
/// sidecars (via `/etc/mzd/services.d/*.toml`) consume `mzdd`'s single source of truth instead of
/// re-parsing `/etc/mzd/guest.toml`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn export_bt_adapter_name_atomic(path: &Path, adapter_name: &str) -> std::io::Result<()> {
    use std::io::{self, Write};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let clean = sanitize_single_line(adapter_name)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty BT adapter name"))?;
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "BT alias path has no parent")
    })?;

    match std::fs::symlink_metadata(parent) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "refusing symlinked or non-directory parent {}",
                        parent.display()
                    ),
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            std::fs::create_dir_all(parent)?;
        }
        Err(e) => return Err(e),
    }

    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "refusing symlinked or non-regular target {}",
                    path.display()
                ),
            ));
        }
    }

    let seq = EXPORT_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = parent.join(format!(".bt-name.tmp.{}.{seq}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);

    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)?;
        f.write_all(format!("{clean}\n").as_bytes())?;
        f.set_permissions(std::fs::Permissions::from_mode(0o644))?;
        f.sync_all()?;
    }

    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Ok(dir_f) = std::fs::File::open(parent) {
        let _ = dir_f.sync_all();
    }
    Ok(())
}
