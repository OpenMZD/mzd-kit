// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-Rust `GLV1` binary wire codec and scalar metadata validators.

use super::{
    GLV1_HEADER_LEN, GLV1_MAGIC, GLV1_MAX_ENTRIES, GLV1_MAX_HANDOFF_BYTES, GLV1_MAX_PATH_LEN,
    GLV1_MAX_PAYLOAD_BYTES, GLV1_VERSION, LiveUsbError,
};
use crate::integrity::{ZeroizingBytes, crc32, read_regular_bounded, zeroize_bytes};
use crate::schema::{CarPlayPairingRegistry, sanitize_timezone};
use crate::vault::validate_vault_rel_path;
use std::path::Path;

pub(super) const GLV1_KIND_WIFI_PSK: u8 = 1;
pub(super) const GLV1_KIND_BLUEZ_FILE: u8 = 2;
pub(super) const GLV1_KIND_CARPLAY_FILE: u8 = 3;
pub(super) const GLV1_KIND_TIMEZONE: u8 = 4;
pub(super) const GLV1_KIND_LAST_BT_MAC: u8 = 5;

#[derive(Clone)]
pub(super) struct Glv1Entry {
    pub(super) kind: u8,
    pub(super) mode: u16,
    pub(super) rel_path: String,
    pub(super) data: Vec<u8>,
}

impl Drop for Glv1Entry {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.data);
    }
}

pub(super) struct Glv1Decoded {
    pub(super) entries: Vec<Glv1Entry>,
}

impl Glv1Decoded {
    pub(super) fn pairing_file_counts(&self) -> (usize, usize) {
        let bz = self
            .entries
            .iter()
            .filter(|e| e.kind == GLV1_KIND_BLUEZ_FILE)
            .count();
        let cp = self
            .entries
            .iter()
            .filter(|e| e.kind == GLV1_KIND_CARPLAY_FILE)
            .count();
        (bz, cp)
    }

    pub(super) fn has_wifi_psk(&self) -> bool {
        self.entries.iter().any(|e| e.kind == GLV1_KIND_WIFI_PSK)
    }
}

pub(super) fn encode_glv1_entries(entries: &[Glv1Entry]) -> Result<ZeroizingBytes, LiveUsbError> {
    if entries.len() > GLV1_MAX_ENTRIES {
        return Err(LiveUsbError::Validation(format!(
            "GLV1 entry count {} exceeds max {GLV1_MAX_ENTRIES}",
            entries.len()
        )));
    }
    let mut payload = ZeroizingBytes::with_capacity(256);
    for entry in entries {
        let path_bytes = entry.rel_path.as_bytes();
        if path_bytes.len() > GLV1_MAX_PATH_LEN {
            return Err(LiveUsbError::Validation(format!(
                "GLV1 entry path len {} exceeds {GLV1_MAX_PATH_LEN}",
                path_bytes.len()
            )));
        }
        let path_len = u16::try_from(path_bytes.len())
            .map_err(|_| LiveUsbError::Validation("GLV1 path_len overflow".to_string()))?;
        let data_len = u16::try_from(entry.data.len())
            .map_err(|_| LiveUsbError::Validation("GLV1 data_len overflow".to_string()))?;
        let needed = payload
            .len()
            .saturating_add(8)
            .saturating_add(path_bytes.len())
            .saturating_add(entry.data.len());
        if needed > GLV1_MAX_PAYLOAD_BYTES {
            return Err(LiveUsbError::Validation(format!(
                "GLV1 payload {} exceeds max {GLV1_MAX_PAYLOAD_BYTES}",
                needed
            )));
        }
        let p = payload.as_mut_vec();
        p.push(entry.kind);
        p.push(0u8); // reserved flags
        p.extend_from_slice(&(entry.mode & 0o777).to_le_bytes());
        p.extend_from_slice(&path_len.to_le_bytes());
        p.extend_from_slice(&data_len.to_le_bytes());
        p.extend_from_slice(path_bytes);
        p.extend_from_slice(&entry.data);
    }

    let mut crc_input = ZeroizingBytes::with_capacity(12 + payload.len());
    {
        let ci = crc_input.as_mut_vec();
        ci.extend_from_slice(&GLV1_MAGIC);
        ci.extend_from_slice(&GLV1_VERSION.to_le_bytes());
        ci.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        ci.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        ci.extend_from_slice(&payload);
    }
    let checksum = crc32(&crc_input);

    let mut out = ZeroizingBytes::with_capacity(GLV1_HEADER_LEN + payload.len());
    {
        let o = out.as_mut_vec();
        o.extend_from_slice(&crc_input[..12]);
        o.extend_from_slice(&checksum.to_le_bytes());
        o.extend_from_slice(&payload);
    }
    Ok(out)
}

pub(super) fn decode_glv1_bytes(raw: &[u8]) -> Result<Glv1Decoded, LiveUsbError> {
    if raw.len() < GLV1_HEADER_LEN || raw.len() > GLV1_MAX_HANDOFF_BYTES {
        return Err(LiveUsbError::Validation(format!(
            "invalid GLV1 length {}",
            raw.len()
        )));
    }
    if raw[0..4] != GLV1_MAGIC {
        return Err(LiveUsbError::Validation("bad GLV1 magic".to_string()));
    }
    let version = u16::from_le_bytes(raw[4..6].try_into().unwrap());
    if version != GLV1_VERSION {
        return Err(LiveUsbError::Validation(format!(
            "unsupported GLV1 version {version}"
        )));
    }
    let entry_count = u16::from_le_bytes(raw[6..8].try_into().unwrap()) as usize;
    if entry_count > GLV1_MAX_ENTRIES {
        return Err(LiveUsbError::Validation(format!(
            "GLV1 entry_count {entry_count} exceeds max {GLV1_MAX_ENTRIES}"
        )));
    }
    let payload_len = u32::from_le_bytes(raw[8..12].try_into().unwrap()) as usize;
    if payload_len > GLV1_MAX_PAYLOAD_BYTES || raw.len() < GLV1_HEADER_LEN + payload_len {
        return Err(LiveUsbError::Validation(format!(
            "truncated/oversized GLV1 payload_len={payload_len}"
        )));
    }
    let expected_crc = u32::from_le_bytes(raw[12..16].try_into().unwrap());
    let payload = &raw[GLV1_HEADER_LEN..GLV1_HEADER_LEN + payload_len];
    let mut crc_input = ZeroizingBytes::with_capacity(12 + payload.len());
    crc_input.as_mut_vec().extend_from_slice(&raw[..12]);
    crc_input.as_mut_vec().extend_from_slice(payload);
    let actual_crc = crc32(&crc_input);
    if actual_crc != expected_crc {
        return Err(LiveUsbError::Validation(format!(
            "GLV1 CRC mismatch: expected {expected_crc:08x}, got {actual_crc:08x}"
        )));
    }

    let mut entries = Vec::with_capacity(entry_count);
    let mut pos = 0usize;
    for _ in 0..entry_count {
        if pos + 8 > payload.len() {
            return Err(LiveUsbError::Validation(
                "truncated GLV1 entry header".to_string(),
            ));
        }
        let kind = payload[pos];
        let flags = payload[pos + 1];
        if flags != 0 {
            return Err(LiveUsbError::Validation(format!(
                "unsupported GLV1 flags 0x{flags:02x}"
            )));
        }
        let mode = u16::from_le_bytes(payload[pos + 2..pos + 4].try_into().unwrap()) & 0o777;
        let path_len = u16::from_le_bytes(payload[pos + 4..pos + 6].try_into().unwrap()) as usize;
        let data_len = u16::from_le_bytes(payload[pos + 6..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        if pos + path_len + data_len > payload.len() {
            return Err(LiveUsbError::Validation(
                "truncated GLV1 entry body".to_string(),
            ));
        }
        let rel_path = std::str::from_utf8(&payload[pos..pos + path_len])
            .map_err(|_| LiveUsbError::Validation("non-UTF-8 GLV1 rel_path".to_string()))?
            .to_string();
        pos += path_len;
        let data = payload[pos..pos + data_len].to_vec();
        pos += data_len;
        match kind {
            GLV1_KIND_WIFI_PSK | GLV1_KIND_TIMEZONE | GLV1_KIND_LAST_BT_MAC => {
                if !rel_path.is_empty() {
                    return Err(LiveUsbError::Validation(
                        "scalar GLV1 entry must have empty rel_path".to_string(),
                    ));
                }
            }
            GLV1_KIND_BLUEZ_FILE | GLV1_KIND_CARPLAY_FILE => {
                validate_vault_rel_path(&rel_path)?;
            }
            other => {
                return Err(LiveUsbError::Validation(format!(
                    "unknown GLV1 entry kind {other}"
                )));
            }
        }
        entries.push(Glv1Entry {
            kind,
            mode,
            rel_path,
            data,
        });
    }
    if pos != payload.len() {
        return Err(LiveUsbError::Validation(
            "trailing bytes inside GLV1 payload".to_string(),
        ));
    }
    Ok(Glv1Decoded { entries })
}

pub(super) fn validate_and_normalize_bt_mac(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() != 17 {
        return None;
    }
    let bytes = trimmed.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if idx % 3 == 2 {
            if b != b':' {
                return None;
            }
        } else if !b.is_ascii_hexdigit() {
            return None;
        }
    }
    let upper = trimmed.to_ascii_uppercase();
    if upper == "00:00:00:00:00:00" || upper == "FF:FF:FF:FF:FF:FF" {
        return None;
    }
    Some(upper)
}

pub(super) fn validate_posix_tz_for_vault(raw: &str) -> Option<String> {
    let tz = sanitize_timezone(raw);
    if tz.is_empty()
        || tz.len() > 64
        || tz.starts_with('/')
        || tz.starts_with('-')
        || tz.contains("..")
        || !tz.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b',' | b'.' | b':' | b'/' | b'-')
        })
    {
        return None;
    }
    Some(tz)
}

pub(super) fn most_recent_bt_mac(pairings: &CarPlayPairingRegistry) -> Option<String> {
    pairings
        .controllers
        .iter()
        .filter_map(|c| {
            c.bt_mac
                .as_deref()
                .and_then(validate_and_normalize_bt_mac)
                .map(|m| (c.last_seen_epoch_s, m))
        })
        .max_by(|(ts_a, mac_a), (ts_b, mac_b)| ts_a.cmp(ts_b).then_with(|| mac_a.cmp(mac_b)))
        .map(|(_, mac)| mac)
}

pub(super) fn read_small_plain_text(path: &Path, max_bytes: u64) -> Option<String> {
    let raw = read_regular_bounded(path, max_bytes).ok()??;
    let mut z = ZeroizingBytes::from_vec(raw);
    let s = std::str::from_utf8(&z).ok()?.trim().to_string();
    zeroize_bytes(&mut z);
    if s.is_empty() { None } else { Some(s) }
}
