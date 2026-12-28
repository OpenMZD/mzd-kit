// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-wear bounded `GLM1` Mesa shader cache save/restore helpers for FAT32 Live-USB.

use super::{LIVE_USB_SHADER_CACHE_FILENAME, LIVE_USB_SHADER_CACHE_MAX_FILE_BYTES, LiveUsbError};
use crate::integrity::{atomic_write_file_on_dev, crc32, read_regular_bounded};
use crate::shader_archive::{
    GLM1_HEADER_LEN, GLM1_MAX_PAYLOAD_CAP, GLM1_VERSION, ShaderArchiveHeader, ShaderCacheOutcome,
    restore_shader_cache_archive, shader_build_id_hash,
};
use std::path::Path;

pub(super) struct PreencodedShader {
    pub(super) archive: Vec<u8>,
    pub(super) file_count: usize,
    pub(super) truncated: bool,
    pub(super) build_id_hash: u32,
}

impl PreencodedShader {
    pub(super) fn payload_crc32(&self) -> u32 {
        crc32(&self.archive)
    }
}

/// Inspect `<data_dir>/mesa-shader-cache.glm1` and return its decoded header ONLY when the full
/// on-disk file is intact (non-symlink, exact length, valid header CRC, valid payload CRC).
fn read_valid_live_usb_shader_header(data_dir: &Path) -> Option<ShaderArchiveHeader> {
    let path = data_dir.join(LIVE_USB_SHADER_CACHE_FILENAME);
    let raw = read_regular_bounded(&path, LIVE_USB_SHADER_CACHE_MAX_FILE_BYTES)
        .ok()
        .flatten()?;
    if raw.len() < GLM1_HEADER_LEN {
        return None;
    }
    let hdr = ShaderArchiveHeader::decode(&raw[..GLM1_HEADER_LEN], GLM1_MAX_PAYLOAD_CAP).ok()?;
    if raw.len() != GLM1_HEADER_LEN + hdr.payload_len as usize {
        return None;
    }
    if crc32(&raw[GLM1_HEADER_LEN..]) != hdr.payload_crc32 {
        return None;
    }
    Some(hdr)
}

pub(super) fn check_existing_live_usb_shader_match(
    data_dir: &Path,
    pre: &PreencodedShader,
) -> Option<u64> {
    let hdr = read_valid_live_usb_shader_header(data_dir)?;
    let matches = hdr.build_id_hash == pre.build_id_hash
        && hdr.payload_len as usize == pre.archive.len()
        && hdr.payload_crc32 == pre.payload_crc32();
    matches.then_some(hdr.seq)
}

pub(super) fn save_live_usb_shader_cache_on_dev(
    data_dir: &Path,
    root_dev: u64,
    pre: &PreencodedShader,
) -> Result<ShaderCacheOutcome, LiveUsbError> {
    let prev_hdr = read_valid_live_usb_shader_header(data_dir);
    let payload_crc = pre.payload_crc32();
    if let Some(hdr) = prev_hdr
        && hdr.build_id_hash == pre.build_id_hash
        && hdr.payload_len as usize == pre.archive.len()
        && hdr.payload_crc32 == payload_crc
    {
        return Ok(ShaderCacheOutcome::Unchanged {
            seq: hdr.seq,
            archive_bytes: pre.archive.len(),
        });
    }
    let next_seq = prev_hdr
        .map(|h| h.seq)
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| LiveUsbError::Validation("GLM1 shader sequence overflow".to_string()))?;
    let hdr = ShaderArchiveHeader {
        version: GLM1_VERSION,
        payload_len: pre.archive.len() as u32,
        payload_crc32: payload_crc,
        build_id_hash: pre.build_id_hash,
        seq: next_seq,
    };
    let mut blob = Vec::with_capacity(GLM1_HEADER_LEN + pre.archive.len());
    blob.extend_from_slice(&hdr.encode());
    blob.extend_from_slice(&pre.archive);
    atomic_write_file_on_dev(
        data_dir,
        LIVE_USB_SHADER_CACHE_FILENAME,
        &blob,
        0o644,
        Some(root_dev),
    )?;
    Ok(ShaderCacheOutcome::Saved {
        seq: next_seq,
        file_count: pre.file_count,
        archive_bytes: pre.archive.len(),
        truncated_to_budget: pre.truncated,
    })
}

/// Strictly fail-open read-only restore of `<data_dir>/mesa-shader-cache.glm1` into `shader_dir`.
/// Rejects symlinks, oversized files, CRC mismatches, stale Mesa build IDs, and path traversal
/// without ever failing boot restoration of settings or pairing vaults.
pub(super) fn restore_live_usb_shader_cache(
    data_dir: &Path,
    shader_dir: &Path,
    expected_build_id: &str,
) -> ShaderCacheOutcome {
    let path = data_dir.join(LIVE_USB_SHADER_CACHE_FILENAME);
    let raw = match read_regular_bounded(&path, LIVE_USB_SHADER_CACHE_MAX_FILE_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return ShaderCacheOutcome::Empty,
        Err(e) => return ShaderCacheOutcome::CorruptIgnored(e.to_string()),
    };
    if raw.len() < GLM1_HEADER_LEN {
        return ShaderCacheOutcome::CorruptIgnored("GLM1 file shorter than header".to_string());
    }
    let hdr = match ShaderArchiveHeader::decode(&raw[..GLM1_HEADER_LEN], GLM1_MAX_PAYLOAD_CAP) {
        Ok(h) => h,
        Err(e) => return ShaderCacheOutcome::CorruptIgnored(e.to_string()),
    };
    if raw.len() != GLM1_HEADER_LEN + hdr.payload_len as usize {
        return ShaderCacheOutcome::CorruptIgnored(format!(
            "GLM1 file length {} != header+payload {}",
            raw.len(),
            GLM1_HEADER_LEN + hdr.payload_len as usize
        ));
    }
    let expected_hash = shader_build_id_hash(expected_build_id);
    if hdr.build_id_hash != expected_hash {
        return ShaderCacheOutcome::BuildIdMismatch {
            stored_hash: hdr.build_id_hash,
            expected_hash,
        };
    }
    let payload = &raw[GLM1_HEADER_LEN..];
    let calc_crc = crc32(payload);
    if calc_crc != hdr.payload_crc32 {
        return ShaderCacheOutcome::CorruptIgnored(format!(
            "GLM1 payload crc mismatch (stored=0x{:08x} calc=0x{calc_crc:08x})",
            hdr.payload_crc32
        ));
    }
    match restore_shader_cache_archive(payload, shader_dir) {
        Ok((file_count, raw_bytes)) => ShaderCacheOutcome::Restored {
            seq: hdr.seq,
            file_count,
            raw_bytes,
        },
        Err(e) => ShaderCacheOutcome::CorruptIgnored(e.to_string()),
    }
}
