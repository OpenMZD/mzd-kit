// SPDX-License-Identifier: GPL-3.0-or-later
//! `GLV1` binary wire encoder and strict CRC32-verified decoder.

use super::{
    MAX_VAULT_ENTRY_COUNT, MAX_VAULT_HANDOFF_BYTES, MAX_VAULT_PAYLOAD_BYTES, VAULT_HEADER_LEN,
    VAULT_MAGIC, VAULT_VERSION, VaultBundle, VaultEntry, VaultEntryKind, VaultHandoffError,
    validate_entry, zeroize_bytes,
};

impl VaultBundle {
    /// Encode this bundle into a bounded `GLV1` binary buffer (`<= 8,192 B`).
    pub fn encode(&self) -> Result<Vec<u8>, VaultHandoffError> {
        if self.entries.len() > MAX_VAULT_ENTRY_COUNT {
            return Err(VaultHandoffError::Overflow {
                needed: self.entries.len(),
                max: MAX_VAULT_ENTRY_COUNT,
            });
        }
        let mut payload = Vec::new();
        for entry in &self.entries {
            validate_entry(entry)?;
            let path_bytes = entry.rel_path.as_bytes();
            let path_len = u16::try_from(path_bytes.len()).map_err(|_| {
                VaultHandoffError::InvalidEntry("entry path exceeds u16".to_string())
            })?;
            let data_len =
                u16::try_from(entry.data.len()).map_err(|_| VaultHandoffError::Overflow {
                    needed: entry.data.len(),
                    max: MAX_VAULT_PAYLOAD_BYTES,
                })?;
            let needed = payload
                .len()
                .saturating_add(8)
                .saturating_add(path_bytes.len())
                .saturating_add(entry.data.len());
            if needed > MAX_VAULT_PAYLOAD_BYTES {
                zeroize_bytes(&mut payload);
                return Err(VaultHandoffError::Overflow {
                    needed: needed + VAULT_HEADER_LEN,
                    max: MAX_VAULT_HANDOFF_BYTES,
                });
            }
            payload.push(entry.kind as u8);
            payload.push(0u8); // flags
            payload.extend_from_slice(&(entry.mode & 0o777).to_le_bytes());
            payload.extend_from_slice(&path_len.to_le_bytes());
            payload.extend_from_slice(&data_len.to_le_bytes());
            payload.extend_from_slice(path_bytes);
            payload.extend_from_slice(&entry.data);
        }

        let total_len = VAULT_HEADER_LEN + payload.len();
        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(&VAULT_MAGIC.to_le_bytes());
        out.extend_from_slice(&VAULT_VERSION.to_le_bytes());
        out.extend_from_slice(&(self.entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        let mut crc_hasher = crc32fast::Hasher::new();
        crc_hasher.update(&out[..12]);
        crc_hasher.update(&payload);
        let crc = crc_hasher.finalize();
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&payload);
        zeroize_bytes(&mut payload);
        Ok(out)
    }

    /// Decode and strictly verify a `GLV1` binary buffer (e.g. read from physical `0x37ff2000`
    /// or `CMUBOOT/greenlight-vault.bin`).
    pub fn decode(raw: &[u8]) -> Result<Self, VaultHandoffError> {
        if raw.len() < VAULT_HEADER_LEN {
            return Err(VaultHandoffError::Truncated(format!(
                "buffer {} < {VAULT_HEADER_LEN} bytes",
                raw.len()
            )));
        }
        let magic = u32::from_le_bytes(raw[0..4].try_into().unwrap());
        if magic == 0 {
            return Err(VaultHandoffError::EmptySlot);
        }
        if magic != VAULT_MAGIC {
            return Err(VaultHandoffError::InvalidMagic(magic));
        }
        let version = u16::from_le_bytes(raw[4..6].try_into().unwrap());
        if version != VAULT_VERSION {
            return Err(VaultHandoffError::UnsupportedVersion(version));
        }
        let entry_count = u16::from_le_bytes(raw[6..8].try_into().unwrap()) as usize;
        if entry_count > MAX_VAULT_ENTRY_COUNT {
            return Err(VaultHandoffError::Overflow {
                needed: entry_count,
                max: MAX_VAULT_ENTRY_COUNT,
            });
        }
        let payload_len = u32::from_le_bytes(raw[8..12].try_into().unwrap()) as usize;
        if payload_len > MAX_VAULT_PAYLOAD_BYTES {
            return Err(VaultHandoffError::Overflow {
                needed: payload_len + VAULT_HEADER_LEN,
                max: MAX_VAULT_HANDOFF_BYTES,
            });
        }
        if raw.len() < VAULT_HEADER_LEN + payload_len {
            return Err(VaultHandoffError::Truncated(format!(
                "declared payload_len={payload_len}, buffer has {}",
                raw.len() - VAULT_HEADER_LEN
            )));
        }
        let expected_crc = u32::from_le_bytes(raw[12..16].try_into().unwrap());
        let payload = &raw[VAULT_HEADER_LEN..VAULT_HEADER_LEN + payload_len];
        let mut crc_hasher = crc32fast::Hasher::new();
        crc_hasher.update(&raw[..12]);
        crc_hasher.update(payload);
        let actual_crc = crc_hasher.finalize();
        if actual_crc != expected_crc {
            return Err(VaultHandoffError::CrcMismatch {
                expected: expected_crc,
                actual: actual_crc,
            });
        }

        let entries = decode_tlv_entries(payload, entry_count)?;
        Ok(Self { entries })
    }
}

fn decode_tlv_entries(
    payload: &[u8],
    entry_count: usize,
) -> Result<Vec<VaultEntry>, VaultHandoffError> {
    let mut entries = Vec::with_capacity(entry_count);
    let mut pos = 0usize;
    for idx in 0..entry_count {
        if pos + 8 > payload.len() {
            return Err(VaultHandoffError::Truncated(format!(
                "entry {idx} header truncated at offset {pos}"
            )));
        }
        let kind = VaultEntryKind::from_u8(payload[pos]).ok_or_else(|| {
            VaultHandoffError::InvalidEntry(format!(
                "unknown entry kind {} at index {idx}",
                payload[pos]
            ))
        })?;
        let flags = payload[pos + 1];
        if flags != 0 {
            return Err(VaultHandoffError::InvalidEntry(format!(
                "unsupported entry flags 0x{flags:02x} at index {idx}"
            )));
        }
        let mode = u16::from_le_bytes(payload[pos + 2..pos + 4].try_into().unwrap()) & 0o777;
        let path_len = u16::from_le_bytes(payload[pos + 4..pos + 6].try_into().unwrap()) as usize;
        let data_len = u16::from_le_bytes(payload[pos + 6..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        if pos + path_len + data_len > payload.len() {
            return Err(VaultHandoffError::Truncated(format!(
                "entry {idx} body exceeds payload_len"
            )));
        }
        let rel_path = std::str::from_utf8(&payload[pos..pos + path_len])
            .map_err(|_| VaultHandoffError::InvalidEntry(format!("entry {idx} path is not UTF-8")))?
            .to_string();
        pos += path_len;
        let data = payload[pos..pos + data_len].to_vec();
        pos += data_len;
        let entry = VaultEntry {
            kind,
            mode,
            rel_path,
            data,
        };
        validate_entry(&entry)?;
        entries.push(entry);
    }
    if pos != payload.len() {
        return Err(VaultHandoffError::InvalidEntry(format!(
            "trailing {} unparsed bytes in vault payload",
            payload.len() - pos
        )));
    }
    Ok(entries)
}
