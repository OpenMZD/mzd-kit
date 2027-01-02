// SPDX-License-Identifier: GPL-3.0-or-later
//! SVR4 `newc`/`crc` CPIO helpers backed by canonical [`mzd_boot_layout::cpio`], plus bounded
//! gzip/CPIO Stage 2 overlay member extraction for verified PID-1 self-upgrade.

#![forbid(unsafe_code)]

use crate::OptionA2Error;
use flate2::bufread::MultiGzDecoder;
use std::io::Read;

pub use mzd_boot_layout::cpio::{
    CPIO_CRC_MAGIC, CPIO_MODE_DIR, CPIO_MODE_REG_EXEC, CPIO_MODE_REG_RO, CPIO_NEWC_HDR_LEN,
    CPIO_NEWC_MAGIC, CPIO_TRAILER_NAME, CpioEntry, ParsedCpioEntry, align4, concat_pad_len,
};

/// POSIX `S_IFMT` file-type mask and `S_IFREG` regular-file mode bits.
const S_IFMT: u32 = 0o170_000;
const S_IFREG: u32 = 0o100_000;

/// Append a single `newc` (`070701`) entry to `out`.
pub fn append_newc_entry(
    out: &mut Vec<u8>,
    ino: u32,
    mode: u32,
    nlink: u32,
    name: &str,
    data: &[u8],
) -> Result<(), OptionA2Error> {
    mzd_boot_layout::cpio::append_newc_entry(out, ino, mode, nlink, name, data)
        .map_err(|e| OptionA2Error::InvalidInput(e.0))
}

/// Build a complete, deterministic, 4-byte-aligned SVR4 `newc` CPIO archive containing
/// `entries` (plus automatic parent directories for nested paths) terminated by `TRAILER!!!`.
pub fn build_newc_archive(entries: &[CpioEntry<'_>]) -> Result<Vec<u8>, OptionA2Error> {
    mzd_boot_layout::cpio::build_newc_archive(entries).map_err(|e| OptionA2Error::InvalidInput(e.0))
}

/// Parse an uncompressed SVR4 `newc` (`070701`) or `crc` (`070702`) CPIO archive and return
/// parsed entries up to the first `TRAILER!!!`.
pub fn parse_newc_entries(archive: &[u8]) -> Result<Vec<ParsedCpioEntry<'_>>, OptionA2Error> {
    mzd_boot_layout::cpio::parse_newc_entries(archive).map_err(|e| OptionA2Error::InvalidInput(e.0))
}

fn decompress_gzip_bounded(
    input: &[u8],
    max_output_bytes: usize,
) -> Result<Vec<u8>, OptionA2Error> {
    if input.len() < 18 {
        return Err(OptionA2Error::InvalidInput(format!(
            "gzip stream too short ({} < 18 bytes)",
            input.len()
        )));
    }
    let mut decoder = MultiGzDecoder::new(input);
    let mut out = Vec::new();
    let limit = (max_output_bytes as u64).saturating_add(1);
    decoder
        .by_ref()
        .take(limit)
        .read_to_end(&mut out)
        .map_err(|e| OptionA2Error::IntegrityMismatch(format!("gzip decompress failed: {e}")))?;
    if out.len() > max_output_bytes {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "gzip decompressed output exceeds safety cap of {max_output_bytes} bytes"
        )));
    }
    Ok(out)
}

fn normalize_cpio_member_name(raw: &str) -> Option<String> {
    let mut s = raw;
    loop {
        if let Some(rest) = s.strip_prefix("./") {
            s = rest;
        } else if let Some(rest) = s.strip_prefix('/') {
            s = rest;
        } else {
            break;
        }
    }
    if s.is_empty()
        || s.ends_with('/')
        || s.contains('\0')
        || s.contains('\\')
        || s.split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }
    Some(s.to_string())
}

fn canonicalize_cpio_archive_entry_name(raw: &str) -> Result<Option<String>, OptionA2Error> {
    if raw.contains('\0') || raw.contains('\\') {
        return Err(OptionA2Error::InvalidInput(format!(
            "stage2-overlay contains forbidden control/backslash entry `{raw}`"
        )));
    }
    let mut segs = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(OptionA2Error::InvalidInput(format!(
                "stage2-overlay contains forbidden parent-traversal entry `{raw}`"
            )));
        }
        segs.push(seg);
    }
    if segs.is_empty() {
        return Ok(None);
    }
    Ok(Some(segs.join("/")))
}

/// Extract a single regular-file member (`wanted_rel`, e.g. `"mzd-boot"`) from a verified Stage 2
/// overlay archive (`stage2-overlay.cpio.gz` or uncompressed `stage2-overlay.cpio`), enforcing a
/// hard uncompressed byte cap (`max_uncompressed_bytes`), scanning the full CPIO stream (including
/// any concatenated archives) to reject duplicate entries normalizing to `wanted_rel`, and
/// rejecting symlinks, directories, traversal paths, or special nodes fail-closed.
pub fn extract_stage2_overlay_member(
    overlay_bytes: &[u8],
    wanted_rel: &str,
    max_uncompressed_bytes: usize,
) -> Result<Vec<u8>, OptionA2Error> {
    let wanted_norm = normalize_cpio_member_name(wanted_rel).ok_or_else(|| {
        OptionA2Error::InvalidInput(format!("invalid wanted CPIO member name `{wanted_rel}`"))
    })?;

    let decompressed: Vec<u8>;
    let cpio_slice: &[u8] = if overlay_bytes.starts_with(&[0x1f, 0x8b]) {
        decompressed = decompress_gzip_bounded(overlay_bytes, max_uncompressed_bytes)?;
        &decompressed
    } else if overlay_bytes.starts_with(CPIO_NEWC_MAGIC)
        || overlay_bytes.starts_with(CPIO_CRC_MAGIC)
    {
        if overlay_bytes.len() > max_uncompressed_bytes {
            return Err(OptionA2Error::InvalidInput(format!(
                "uncompressed CPIO overlay exceeds maximum limit ({} > {max_uncompressed_bytes})",
                overlay_bytes.len()
            )));
        }
        overlay_bytes
    } else {
        return Err(OptionA2Error::InvalidInput(
            "stage2-overlay must be gzip (1f 8b) or SVR4 newc/crc CPIO (070701/070702)".to_string(),
        ));
    };

    let entries = mzd_boot_layout::cpio::parse_all_newc_stream_entries(cpio_slice)
        .map_err(|e| OptionA2Error::InvalidInput(e.0))?;
    let mut found: Option<&[u8]> = None;
    for entry in entries {
        let Some(norm) = canonicalize_cpio_archive_entry_name(&entry.name)? else {
            continue;
        };
        if norm == wanted_norm {
            if found.is_some() {
                return Err(OptionA2Error::InvalidInput(format!(
                    "stage2-overlay contains duplicate entries normalizing to `{wanted_norm}` (duplicate `{}`)",
                    entry.name
                )));
            }
            if (entry.mode & S_IFMT) != S_IFREG {
                return Err(OptionA2Error::InvalidInput(format!(
                    "stage2-overlay member `{}` is not a regular file (mode=0o{:o})",
                    entry.name, entry.mode
                )));
            }
            found = Some(entry.data);
        }
    }
    found.map(<[u8]>::to_vec).ok_or_else(|| {
        OptionA2Error::InvalidInput(format!(
            "stage2-overlay does not contain regular member `{wanted_norm}`"
        ))
    })
}

#[cfg(test)]
mod tests;
