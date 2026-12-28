// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-dependency `GLP1` envelope verifier and targeted JSON extractor for `GL_DATA`.

use super::collect::read_optional_small_text;
use super::{
    VaultHandoffError, ZeroizingRawBuf, crc32_ieee, crc32_update, validate_and_normalize_bt_mac,
    validate_posix_tz, validate_vault_rel_path, validate_wifi_psk, zeroize_bytes,
};
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Maximum size of a `GLP1` persisted vault/settings file read during `vault-pack` (512 KiB).
const MAX_SOURCE_GLP1_BYTES: u64 = 512 * 1024;

pub(super) fn load_from_gl_data_dir(
    data_dir: &Path,
    wifi_psk: &mut Option<String>,
    timezone: &mut Option<String>,
    last_bt_mac: &mut Option<String>,
    bluez_files: &mut BTreeMap<String, (u16, Vec<u8>)>,
    carplay_files: &mut BTreeMap<String, (u16, Vec<u8>)>,
) -> Result<(), VaultHandoffError> {
    // Support passing either `/mnt/data` or `/mnt/data/greenlight-data`
    let base = if data_dir.join("greenlight-data").is_dir() {
        data_dir.join("greenlight-data")
    } else {
        data_dir.to_path_buf()
    };

    // 1. Plain-text fallbacks (`wifi_psk`, `timezone`, `last_paired_iphone_mac`) alongside GLP1 files
    if let Some(raw) = read_optional_small_text(&base.join("wifi_psk"), 128)? {
        let t = raw.trim();
        if validate_wifi_psk(t).is_ok() {
            *wifi_psk = Some(t.to_string());
        }
    }
    if let Some(raw) = read_optional_small_text(&base.join("timezone"), 128)? {
        let t = raw.trim();
        if validate_posix_tz(t).is_ok() {
            *timezone = Some(t.to_string());
        }
    }
    // Priority 1 (matches board/mazda-gen1/init/lib-runtime.sh:256-270): explicit plain-text MAC
    if let Some(raw) = read_optional_small_text(&base.join("last_paired_iphone_mac"), 64)?
        && let Ok(norm) = validate_and_normalize_bt_mac(raw.trim())
    {
        *last_bt_mac = Some(norm);
    }

    // 2. `settings.glp` (+ `.bak`) -> `"timezone"`
    if let Some(json) = load_glp1_double_buffered(&base.join("settings.glp"))?
        && let Some(tz) = extract_json_string_field(&json, "timezone")
        && validate_posix_tz(&tz).is_ok()
    {
        *timezone = Some(tz);
    }

    // 3. `carplay_pairings.glp` (+ `.bak`) -> `"wifi_wpa2_passphrase"` + most recently seen `"bt_mac"`
    //    (highest `last_seen_epoch_s`, matching `lib-runtime.sh:272-295`, unless overridden by
    //    priority-1 `last_paired_iphone_mac` above).
    if let Some(mut json) = load_glp1_double_buffered(&base.join("carplay_pairings.glp"))? {
        if let Some(psk) = extract_json_string_field(&json, "wifi_wpa2_passphrase")
            && validate_wifi_psk(&psk).is_ok()
        {
            *wifi_psk = Some(psk);
        }
        if last_bt_mac.is_none()
            && let Some(norm) = extract_most_recent_bt_mac(&json)
        {
            *last_bt_mac = Some(norm);
        }
        unsafe { zeroize_bytes(json.as_bytes_mut()) };
    }

    // 4. `vaults/bluez.vault` (+ `.bak`)
    let vaults_dir = base.join("vaults");
    if let Some(mut json) = load_glp1_double_buffered(&vaults_dir.join("bluez.vault"))? {
        parse_glp1_vault_snapshot_files(&json, bluez_files)?;
        unsafe { zeroize_bytes(json.as_bytes_mut()) };
    }

    // 5. `vaults/carplay-homekit.vault` (+ `.bak`)
    if let Some(mut json) = load_glp1_double_buffered(&vaults_dir.join("carplay-homekit.vault"))? {
        parse_glp1_vault_snapshot_files(&json, carplay_files)?;
        unsafe { zeroize_bytes(json.as_bytes_mut()) };
    }

    Ok(())
}

fn load_glp1_double_buffered(primary: &Path) -> Result<Option<String>, VaultHandoffError> {
    let bak = PathBuf::from(format!("{}.bak", primary.display()));
    match load_glp1_verified(primary) {
        Ok(Some(json)) => Ok(Some(json)),
        Ok(None) | Err(_) => load_glp1_verified(&bak),
    }
}

/// Extract the valid `bt_mac` with the highest `last_seen_epoch_s` across JSON objects in
/// `carplay_pairings.glp` (parity with `board/mazda-gen1/init/lib-runtime.sh:272-295`).
fn extract_most_recent_bt_mac(json: &str) -> Option<String> {
    let bytes = json.as_bytes();
    let mut in_str = false;
    let mut esc = false;
    let mut stack: Vec<usize> = Vec::new();
    let mut best: Option<(u64, String)> = None;

    for (i, &b) in bytes.iter().enumerate() {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => stack.push(i),
            b'}' => {
                if let Some(start) = stack.pop() {
                    // Only inspect leaf controller objects (depth >= 1 inside root object)
                    if !stack.is_empty() {
                        let obj = &json[start..=i];
                        if let Some(mac) = extract_json_string_field(obj, "bt_mac")
                            && let Ok(norm) = validate_and_normalize_bt_mac(&mac)
                        {
                            let ts = extract_json_u64_field(obj, "last_seen_epoch_s").unwrap_or(0);
                            let replace = match &best {
                                None => true,
                                Some((best_ts, _)) => ts > *best_ts,
                            };
                            if replace {
                                best = Some((ts, norm));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if let Some((_, mac)) = best {
        return Some(mac);
    }
    extract_json_string_field(json, "bt_mac")
        .and_then(|mac| validate_and_normalize_bt_mac(&mac).ok())
}

/// Parse and verify a `GLP1` framed file (`greenlight-persist` format), returning the verified
/// UTF-8 JSON body.
fn load_glp1_verified(path: &Path) -> Result<Option<String>, VaultHandoffError> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(VaultHandoffError::Io(format!(
                "open {}: {e}",
                path.display()
            )));
        }
    };
    let meta = file
        .metadata()
        .map_err(|e| VaultHandoffError::Io(format!("fstat {}: {e}", path.display())))?;
    if !meta.file_type().is_file() || meta.len() > MAX_SOURCE_GLP1_BYTES {
        return Err(VaultHandoffError::InvalidEntry(format!(
            "GLP1 file {} invalid or exceeds size cap",
            path.display()
        )));
    }
    let mut raw_guard = ZeroizingRawBuf(Vec::new());
    file.take(MAX_SOURCE_GLP1_BYTES + 1)
        .read_to_end(&mut raw_guard.0)
        .map_err(|e| VaultHandoffError::Io(format!("read {}: {e}", path.display())))?;
    let raw = raw_guard.0.as_slice();
    let Some(nl) = raw.iter().position(|&b| b == b'\n') else {
        return Err(VaultHandoffError::InvalidEntry(format!(
            "GLP1 header missing newline in {}",
            path.display()
        )));
    };
    let hdr = std::str::from_utf8(&raw[..nl]).map_err(|_| {
        VaultHandoffError::InvalidEntry(format!("GLP1 header non-UTF-8 in {}", path.display()))
    })?;
    let body = &raw[nl + 1..];

    let mut tokens = hdr.split_whitespace();
    if tokens.next() != Some("GLP1") {
        return Err(VaultHandoffError::InvalidEntry(format!(
            "missing GLP1 magic in {}",
            path.display()
        )));
    }
    let mut crc_hex: Option<&str> = None;
    let mut schema: Option<u32> = None;
    let mut generation: Option<u64> = None;
    let mut ts: Option<u64> = None;
    let mut len: Option<usize> = None;
    for tok in tokens {
        if let Some((k, v)) = tok.split_once('=') {
            match k {
                "crc32" => crc_hex = Some(v),
                "schema" => schema = v.parse().ok(),
                "gen" => generation = v.parse().ok(),
                "ts" => ts = v.parse().ok(),
                "len" => len = v.parse().ok(),
                _ => {}
            }
        }
    }
    let (Some(crc_s), Some(schema_v), Some(gen_v), Some(ts_v), Some(len_v)) =
        (crc_hex, schema, generation, ts, len)
    else {
        return Err(VaultHandoffError::InvalidEntry(format!(
            "incomplete GLP1 header in {}",
            path.display()
        )));
    };
    let expected_crc = u32::from_str_radix(crc_s, 16).map_err(|_| {
        VaultHandoffError::InvalidEntry(format!("invalid GLP1 crc32 in {}", path.display()))
    })?;
    if body.len() != len_v {
        return Err(VaultHandoffError::InvalidEntry(format!(
            "GLP1 body length mismatch in {}",
            path.display()
        )));
    }
    let canonical = format!("GLP1 schema={schema_v} gen={gen_v} ts={ts_v} len={len_v}\n");
    let actual_crc =
        crc32_update(crc32_update(0xffff_ffffu32, canonical.as_bytes()), body) ^ 0xffff_ffffu32;
    if actual_crc != expected_crc {
        return Err(VaultHandoffError::CrcMismatch {
            expected: expected_crc,
            actual: actual_crc,
        });
    }
    let body_str = String::from_utf8(body.to_vec()).map_err(|_| {
        VaultHandoffError::InvalidEntry(format!("GLP1 body non-UTF-8 in {}", path.display()))
    })?;
    Ok(Some(body_str))
}

fn parse_glp1_vault_snapshot_files(
    json: &str,
    out: &mut BTreeMap<String, (u16, Vec<u8>)>,
) -> Result<(), VaultHandoffError> {
    // Locate `"files"` array and parse each `{...}` VaultFileEntry object cleanly.
    let Some(files_key) = json.find("\"files\"") else {
        return Ok(());
    };
    let after = &json[files_key + 7..];
    let Some(arr_start) = after.find('[') else {
        return Ok(());
    };
    let bytes = after.as_bytes();
    let mut i = arr_start + 1;
    let mut in_str = false;
    let mut esc = false;
    let mut obj_depth = 0usize;
    let mut obj_start = None;

    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
        } else {
            match b {
                b'"' => in_str = true,
                b'{' => {
                    if obj_depth == 0 {
                        obj_start = Some(i);
                    }
                    obj_depth += 1;
                }
                b'}' => {
                    if obj_depth > 0 {
                        obj_depth -= 1;
                        if obj_depth == 0
                            && let Some(start) = obj_start.take()
                        {
                            let obj = &after[start..=i];
                            if let (Some(rel_path), Some(mode), Some(expected_crc), Some(mut b64)) = (
                                extract_json_string_field(obj, "rel_path"),
                                extract_json_u64_field(obj, "mode"),
                                extract_json_u64_field(obj, "crc32"),
                                extract_json_string_field(obj, "data_b64"),
                            ) {
                                validate_vault_rel_path(&rel_path)?;
                                let mut decoded = b64_decode(&b64)?;
                                unsafe { zeroize_bytes(b64.as_bytes_mut()) };
                                let actual_crc = crc32_ieee(&decoded);
                                if actual_crc != expected_crc as u32 {
                                    zeroize_bytes(&mut decoded);
                                    return Err(VaultHandoffError::CrcMismatch {
                                        expected: expected_crc as u32,
                                        actual: actual_crc,
                                    });
                                }
                                out.insert(rel_path, ((mode as u16) & 0o777, decoded));
                            }
                        }
                    }
                }
                b']' if obj_depth == 0 => break,
                _ => {}
            }
        }
        i += 1;
    }
    Ok(())
}

fn extract_json_string_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let mut search_off = 0usize;
    while let Some(pos) = json[search_off..].find(&needle) {
        let mut idx = search_off + pos + needle.len();
        let bytes = json.as_bytes();
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx < bytes.len() && bytes[idx] == b':' {
            idx += 1;
            while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                idx += 1;
            }
            if idx < bytes.len() && bytes[idx] == b'"' {
                return parse_json_string_at(json, idx).map(|(s, _)| s);
            }
        }
        search_off += pos + needle.len();
    }
    None
}

fn extract_json_u64_field(json: &str, key: &str) -> Option<u64> {
    let needle = format!("\"{key}\"");
    let mut search_off = 0usize;
    while let Some(pos) = json[search_off..].find(&needle) {
        let mut idx = search_off + pos + needle.len();
        let bytes = json.as_bytes();
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx < bytes.len() && bytes[idx] == b':' {
            idx += 1;
            while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                idx += 1;
            }
            let start = idx;
            while idx < bytes.len() && bytes[idx].is_ascii_digit() {
                idx += 1;
            }
            if idx > start {
                return json[start..idx].parse::<u64>().ok();
            }
        }
        search_off += pos + needle.len();
    }
    None
}

fn parse_json_string_at(s: &str, quote_idx: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(quote_idx) != Some(&b'"') {
        return None;
    }
    let mut out = String::new();
    let mut i = quote_idx + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some((out, i + 1)),
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    return None;
                }
                match bytes[i] {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        if i + 4 >= bytes.len() {
                            return None;
                        }
                        let hex = std::str::from_utf8(&bytes[i + 1..i + 5]).ok()?;
                        let code = u32::from_str_radix(hex, 16).ok()?;
                        out.push(char::from_u32(code)?);
                        i += 4;
                    }
                    _ => return None,
                }
                i += 1;
            }
            _ => {
                let ch = s[i..].chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    None
}

fn b64_decode(input: &str) -> Result<Vec<u8>, VaultHandoffError> {
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err(VaultHandoffError::InvalidEntry(
            "invalid base64 length".to_string(),
        ));
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for chunk in bytes.as_chunks::<4>().0 {
        let mut vals = [0u8; 4];
        let mut pad = 0usize;
        for (i, &c) in chunk.iter().enumerate() {
            if c == b'=' {
                pad += 1;
                vals[i] = 0;
            } else {
                if pad > 0 {
                    return Err(VaultHandoffError::InvalidEntry(
                        "invalid base64 padding".to_string(),
                    ));
                }
                vals[i] = match c {
                    b'A'..=b'Z' => c - b'A',
                    b'a'..=b'z' => c - b'a' + 26,
                    b'0'..=b'9' => c - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    _ => {
                        return Err(VaultHandoffError::InvalidEntry(
                            "invalid base64 character".to_string(),
                        ));
                    }
                };
            }
        }
        if pad > 2 {
            return Err(VaultHandoffError::InvalidEntry(
                "too many base64 padding bytes".to_string(),
            ));
        }
        let n = ((u32::from(vals[0])) << 18)
            | ((u32::from(vals[1])) << 12)
            | ((u32::from(vals[2])) << 6)
            | u32::from(vals[3]);
        out.push(((n >> 16) & 0xff) as u8);
        if pad < 2 {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if pad == 0 {
            out.push((n & 0xff) as u8);
        }
    }
    Ok(out)
}
