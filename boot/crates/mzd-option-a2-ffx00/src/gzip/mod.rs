// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded multi-member RFC 1952 gzip decompressor backed by `flate2` (`zlib-rs`).
//!
//! Used by Stage 2 PID-1 verified USB self-upgrade (`stage2-overlay.cpio.gz` -> `/mzd-boot`)
//! inside Stock `3.0.35` initramfs where no `/bin/gunzip` is guaranteed.

#![forbid(unsafe_code)]

#[cfg(test)]
mod tests;

use crate::OptionA2Error;
use flate2::bufread::MultiGzDecoder;
use std::io::Read;

/// Decompress one or more concatenated RFC 1952 gzip members from `input` into a freshly
/// allocated buffer bounded strictly to `max_output_bytes`, verifying member headers, CRC-32,
/// and `ISIZE` fail-closed.
pub fn decompress_gzip_bounded(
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
