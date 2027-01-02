// SPDX-License-Identifier: GPL-3.0-or-later
//! OS name/version formatting, SHA-256 identity comparison, and ETA formatting helpers.

#![forbid(unsafe_code)]

/// Default display label when an installed or USB OS omits `name`.
pub const DEFAULT_UNNAMED_OS: &str = "<unnamed>";
/// Default installed OS display name when none is configured.
pub const DEFAULT_INSTALLED_NAME: &str = DEFAULT_UNNAMED_OS;
/// Default USB OS display name when `.mzd` `manifest.toml` omits `name`.
pub const DEFAULT_USB_NAME: &str = DEFAULT_UNNAMED_OS;
/// Default Crash Recovery countdown before booting stock Mazda Connect (seconds).
pub const DEFAULT_RECOVERY_COUNTDOWN_S: u8 = 12;
/// Default auto-restart countdown shown on `Install Complete` / `Update Complete` (seconds).
pub const DEFAULT_COMPLETE_AUTO_RESTART_S: u8 = 3;

/// Maximum combined display label length (`32` name + `1` space + `24` version).
pub const MAX_DISPLAY_LABEL_LEN: usize = 57;
/// Maximum sanitized printable-ASCII diagnostic detail length rendered on `Screen::Error`.
pub const MAX_ERROR_DETAIL_LEN: usize = 240;

/// Sanitize a diagnostic error detail string for safe proportional Inter rendering:
/// collapses control characters and repeated whitespace into single ASCII spaces, keeps strictly
/// printable ASCII (`0x20..=0x7e`), trims ends, and bounds length to [`MAX_ERROR_DETAIL_LEN`].
pub fn sanitize_error_detail(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_ERROR_DETAIL_LEN));
    let mut prev_space = true;
    for ch in raw.chars() {
        if out.len() >= MAX_ERROR_DETAIL_LEN {
            break;
        }
        let cp = ch as u32;
        if (0x21..=0x7e).contains(&cp) {
            out.push(ch);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Sanitize a display OS name (printable ASCII only, trimmed, capped at 32 chars).
pub fn sanitize_os_name(raw: Option<&str>, fallback: &str) -> String {
    sanitize_ascii_bounded(raw, 32, fallback)
}

/// Sanitize a pre-formatted `<Name>` or `<Name> <Version>` display label (capped at 57 chars).
pub fn sanitize_os_label(raw: Option<&str>, fallback: &str) -> String {
    sanitize_ascii_bounded(raw, MAX_DISPLAY_LABEL_LEN, fallback)
}

fn sanitize_ascii_bounded(raw: Option<&str>, max_len: usize, fallback: &str) -> String {
    let Some(s) = raw else {
        return fallback.to_string();
    };
    let cleaned: String = s
        .trim()
        .chars()
        .filter(|c| c.is_ascii() && (0x20..=0x7e).contains(&(*c as u32)))
        .take(max_len)
        .collect();
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned
    }
}

/// Sanitize an optional short ASCII OS version (<= 24 chars); returns `None` if omitted/blank.
pub fn sanitize_os_version(raw: Option<&str>) -> Option<String> {
    let s = raw?;
    let cleaned: String = s
        .trim()
        .chars()
        .filter(|c| c.is_ascii() && (0x20..=0x7e).contains(&(*c as u32)))
        .take(24)
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Format `<Name> <Version>` when `version` is non-empty (skipping duplicate appends if
/// `<Name>` already contains `<Version>`), or `<Name>` (`<unnamed>` when omitted) with zero
/// trailing whitespace when `version` is absent.
pub fn format_os_label(name: Option<&str>, version: Option<&str>) -> String {
    match sanitize_os_version(version) {
        Some(ver) => {
            let full = sanitize_os_label(name, DEFAULT_UNNAMED_OS);
            if full.contains(ver.as_str()) {
                full
            } else {
                let base = sanitize_os_name(name, DEFAULT_UNNAMED_OS);
                format!("{base} {ver}")
            }
        }
        None => sanitize_os_label(name, DEFAULT_UNNAMED_OS),
    }
}

/// Split a combined OS label such as `"Greenlight 0.4.0"` or `"MyOS v1.0"` into
/// `(base_name, Some(version))`, or `(trimmed, None)` when no trailing version token is present.
pub fn split_os_name_version(full: &str) -> (&str, Option<&str>) {
    let trimmed = full.trim();
    if let Some(idx) = trimmed.rfind(' ') {
        let base = trimmed[..idx].trim_end();
        let tail = &trimmed[idx + 1..];
        if !base.is_empty() && !tail.is_empty() {
            let bytes = tail.as_bytes();
            let looks_like_ver = bytes[0].is_ascii_digit()
                || (matches!(bytes[0], b'v' | b'V')
                    && bytes.get(1).is_some_and(u8::is_ascii_digit));
            if looks_like_ver {
                return (base, Some(tail));
            }
        }
    }
    (trimmed, None)
}

pub(super) fn strip_trailing_version<'a>(name: &'a str, ver: &str) -> &'a str {
    let trimmed = name.trim();
    if let Some(prefix) = trimmed.strip_suffix(ver) {
        let base = prefix.trim_end();
        if !base.is_empty() && prefix.len() > base.len() {
            return base;
        }
    }
    trimmed
}

/// Extract the first 8 ASCII hex digits of a SHA-256 string (trimmed), or `None` if absent
/// or not starting with 8 valid ASCII hexadecimal characters.
pub fn short_sha8(raw: Option<&str>) -> Option<&str> {
    let s = raw?.trim();
    let prefix = s.get(..8)?;
    if prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(prefix)
    } else {
        None
    }
}

/// Return `true` when an existing installed OS and a target USB bundle represent the same OS
/// (preferring explicit non-empty `id` equality when both sides provide `id`, otherwise falling
/// back to non-empty, non-`<unnamed>` base-name ASCII case-insensitive equality).
pub fn is_same_os_identity(
    installed_id: Option<&str>,
    installed_base: &str,
    usb_id: Option<&str>,
    usb_base: &str,
) -> bool {
    let inst_id = installed_id.map(str::trim).filter(|s| !s.is_empty());
    let target_id = usb_id.map(str::trim).filter(|s| !s.is_empty());
    match (inst_id, target_id) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => {
            let a = installed_base.trim();
            let b = usb_base.trim();
            !a.is_empty()
                && !b.is_empty()
                && a != DEFAULT_UNNAMED_OS
                && b != DEFAULT_UNNAMED_OS
                && a.eq_ignore_ascii_case(b)
        }
    }
}

/// Compute lowercase 8-char SHA-256 transition `(old8, new8)` for a same-OS non-release upgrade
/// when both builds share the same version string (or both omit version) and carry distinct
/// valid `rootfs_tar_sha256` prefixes.
pub fn compute_upgrade_sha_transition(
    installed_ver: Option<&str>,
    installed_rootfs_sha256: Option<&str>,
    usb_ver: Option<&str>,
    usb_rootfs_sha256: Option<&str>,
) -> Option<(String, String)> {
    let inst_v = installed_ver.map(str::trim).filter(|s| !s.is_empty());
    let usb_v = usb_ver.map(str::trim).filter(|s| !s.is_empty());
    let same_ver = match (inst_v, usb_v) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        (None, None) => true,
        _ => false,
    };
    if !same_ver {
        return None;
    }
    let old8 = short_sha8(installed_rootfs_sha256)?.to_ascii_lowercase();
    let new8 = short_sha8(usb_rootfs_sha256)?.to_ascii_lowercase();
    if old8 == new8 {
        return None;
    }
    Some((old8, new8))
}

pub(super) fn normalize_mzd_boot_version(raw: &str) -> &str {
    let t = raw.trim();
    if let Some(rest) = t.strip_prefix('v').or_else(|| t.strip_prefix('V')) {
        if rest.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            return rest;
        }
    }
    t
}

/// Format dynamic ETA cleanly from seconds remaining (never hardcodes "2-4 min").
pub fn format_eta_secs(eta_secs: Option<u16>) -> Option<String> {
    let s = eta_secs?;
    if s == 0 {
        return None;
    }
    if s < 45 {
        Some("Less than 1 min remaining".to_string())
    } else {
        let mins = s.div_ceil(60);
        Some(format!("About {mins} min remaining"))
    }
}
