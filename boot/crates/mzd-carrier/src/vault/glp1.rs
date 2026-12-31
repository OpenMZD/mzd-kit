// SPDX-License-Identifier: GPL-3.0-or-later
//! `GLP1` envelope verifier and `serde_json` extractor for `GL_DATA`.

use super::collect::read_optional_small_text;
use super::{
    VaultHandoffError, ZeroizingRawBuf, ZeroizingString, crc32_ieee, validate_and_normalize_bt_mac,
    validate_posix_tz, validate_vault_rel_path, validate_wifi_psk, zeroize_bytes,
};
use base64::Engine as _;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Maximum size of a `GLP1` persisted vault/settings file read during `vault-pack` (512 KiB).
const MAX_SOURCE_GLP1_BYTES: u64 = 512 * 1024;

#[derive(Deserialize)]
struct SettingsDoc {
    timezone: Option<String>,
}

#[derive(Deserialize)]
struct VaultSnapshotDoc {
    #[serde(default)]
    files: Vec<VaultSnapshotFile>,
}

#[derive(Deserialize)]
struct VaultSnapshotFile {
    rel_path: Option<String>,
    mode: Option<u32>,
    crc32: Option<u32>,
    data_b64: Option<String>,
}

impl Drop for VaultSnapshotFile {
    fn drop(&mut self) {
        if let Some(ref mut b64) = self.data_b64 {
            unsafe { zeroize_bytes(b64.as_bytes_mut()) };
        }
    }
}

struct ZeroizingJsonValue(serde_json::Value);

impl ZeroizingJsonValue {
    fn zeroize_value(val: &mut serde_json::Value) {
        match val {
            serde_json::Value::String(s) => unsafe { zeroize_bytes(s.as_bytes_mut()) },
            serde_json::Value::Array(items) => {
                for item in items {
                    Self::zeroize_value(item);
                }
            }
            serde_json::Value::Object(map) => {
                for child in map.values_mut() {
                    Self::zeroize_value(child);
                }
            }
            _ => {}
        }
    }
}

impl Drop for ZeroizingJsonValue {
    fn drop(&mut self) {
        Self::zeroize_value(&mut self.0);
    }
}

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
        && let Ok(doc) = serde_json::from_str::<SettingsDoc>(&json.0)
        && let Some(tz) = doc.timezone
        && validate_posix_tz(&tz).is_ok()
    {
        *timezone = Some(tz);
    }

    // 3. `carplay_pairings.glp` (+ `.bak`) -> `"wifi_wpa2_passphrase"` + most recently seen `"bt_mac"`
    //    (highest `last_seen_epoch_s`, matching `lib-runtime.sh:272-295`, unless overridden by
    //    priority-1 `last_paired_iphone_mac` above).
    if let Some(json) = load_glp1_double_buffered(&base.join("carplay_pairings.glp"))?
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&json.0).map(ZeroizingJsonValue)
    {
        if let Some(psk) = val.0.get("wifi_wpa2_passphrase").and_then(|v| v.as_str())
            && validate_wifi_psk(psk).is_ok()
        {
            *wifi_psk = Some(psk.to_string());
        }
        if last_bt_mac.is_none()
            && let Some(norm) = extract_most_recent_bt_mac(&val.0)
        {
            *last_bt_mac = Some(norm);
        }
    }

    // 4. `vaults/bluez.vault` (+ `.bak`)
    let vaults_dir = base.join("vaults");
    if let Some(json) = load_glp1_double_buffered(&vaults_dir.join("bluez.vault"))? {
        parse_glp1_vault_snapshot_files(&json.0, bluez_files)?;
    }

    // 5. `vaults/carplay-homekit.vault` (+ `.bak`)
    if let Some(json) = load_glp1_double_buffered(&vaults_dir.join("carplay-homekit.vault"))? {
        parse_glp1_vault_snapshot_files(&json.0, carplay_files)?;
    }

    Ok(())
}

fn load_glp1_double_buffered(primary: &Path) -> Result<Option<ZeroizingString>, VaultHandoffError> {
    let bak = PathBuf::from(format!("{}.bak", primary.display()));
    match load_glp1_verified(primary) {
        Ok(Some(json)) => Ok(Some(json)),
        Ok(None) | Err(_) => load_glp1_verified(&bak),
    }
}

/// Extract the valid `bt_mac` with the highest `last_seen_epoch_s` across nested JSON objects in
/// `carplay_pairings.glp` (falling back to a top-level `bt_mac` if no nested entry exists).
fn extract_most_recent_bt_mac(root: &serde_json::Value) -> Option<String> {
    fn walk(val: &serde_json::Value, depth: usize, best: &mut Option<(u64, String)>) {
        match val {
            serde_json::Value::Object(map) => {
                if depth >= 1
                    && let Some(mac) = map.get("bt_mac").and_then(|v| v.as_str())
                    && let Ok(norm) = validate_and_normalize_bt_mac(mac)
                {
                    let ts = map
                        .get("last_seen_epoch_s")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let replace = match best {
                        None => true,
                        Some((best_ts, _)) => ts > *best_ts,
                    };
                    if replace {
                        *best = Some((ts, norm));
                    }
                }
                for child in map.values() {
                    walk(child, depth + 1, best);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    walk(item, depth, best);
                }
            }
            _ => {}
        }
    }

    let mut best = None;
    walk(root, 0, &mut best);
    if let Some((_, mac)) = best {
        return Some(mac);
    }
    root.get("bt_mac")
        .and_then(|v| v.as_str())
        .and_then(|mac| validate_and_normalize_bt_mac(mac).ok())
}

/// Parse and verify a `GLP1` framed file (`greenlight-persist` format), returning the verified
/// UTF-8 JSON body wrapped in a zeroizing RAII guard.
fn load_glp1_verified(path: &Path) -> Result<Option<ZeroizingString>, VaultHandoffError> {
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
    let mut crc_hasher = crc32fast::Hasher::new();
    crc_hasher.update(canonical.as_bytes());
    crc_hasher.update(body);
    let actual_crc = crc_hasher.finalize();
    if actual_crc != expected_crc {
        return Err(VaultHandoffError::CrcMismatch {
            expected: expected_crc,
            actual: actual_crc,
        });
    }
    let body_str = std::str::from_utf8(body).map_err(|_| {
        VaultHandoffError::InvalidEntry(format!("GLP1 body non-UTF-8 in {}", path.display()))
    })?;
    Ok(Some(ZeroizingString(body_str.to_owned())))
}

fn parse_glp1_vault_snapshot_files(
    json: &str,
    out: &mut BTreeMap<String, (u16, Vec<u8>)>,
) -> Result<(), VaultHandoffError> {
    let mut doc: VaultSnapshotDoc = serde_json::from_str(json)
        .map_err(|e| VaultHandoffError::InvalidEntry(format!("invalid GLP1 vault JSON: {e}")))?;
    let mut staged: Vec<(String, u16, ZeroizingRawBuf)> = Vec::with_capacity(doc.files.len());
    for entry in &mut doc.files {
        if let (Some(rel_path), Some(mode), Some(expected_crc), Some(b64)) = (
            entry.rel_path.take(),
            entry.mode,
            entry.crc32,
            entry.data_b64.as_deref(),
        ) {
            validate_vault_rel_path(&rel_path)?;
            let decoded = ZeroizingRawBuf(
                base64::engine::general_purpose::STANDARD
                    .decode(b64.as_bytes())
                    .map_err(|e| VaultHandoffError::InvalidEntry(format!("invalid base64: {e}")))?,
            );
            let actual_crc = crc32_ieee(&decoded.0);
            if actual_crc != expected_crc {
                return Err(VaultHandoffError::CrcMismatch {
                    expected: expected_crc,
                    actual: actual_crc,
                });
            }
            staged.push((rel_path, (mode as u16) & 0o777, decoded));
        }
    }
    for (rel_path, mode, mut decoded) in staged {
        out.insert(rel_path, (mode, std::mem::take(&mut decoded.0)));
    }
    Ok(())
}
