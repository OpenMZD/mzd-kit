// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-safe, zero-dependency RFC 1952 (gzip) + RFC 1951 (DEFLATE) bounded decompressor.
//!
//! Used by Stage 2 PID-1 verified USB self-upgrade (`stage2-overlay.cpio.gz` -> `/mzd-boot`)
//! inside Stock `3.0.35` initramfs where no `/bin/gunzip` or external crate dependencies exist.
//!
//! Safety invariants:
//! - `#![forbid(unsafe_code)]`, zero external crate dependencies.
//! - Hard `max_output_bytes` ceiling prevents OOM / zip-bomb exhaustion on 512 MiB CMU RAM.
//! - Thin stack frames (all Huffman tables heap-allocated) safe for Stock `3.0.35` 128 KiB stacks.
//! - Verifies RFC 1952 header flags, optional `FHCRC`, IEEE CRC-32, and `ISIZE` fail-closed.

#![forbid(unsafe_code)]

mod huffman;
mod inflate;

#[cfg(test)]
mod tests;

use crate::OptionA2Error;
use inflate::inflate_member;

pub(super) const GZIP_ID1: u8 = 0x1f;
pub(super) const GZIP_ID2: u8 = 0x8b;
pub(super) const GZIP_CM_DEFLATE: u8 = 8;

pub(super) const F_HCRC: u8 = 0x02;
pub(super) const F_EXTRA: u8 = 0x04;
pub(super) const F_NAME: u8 = 0x08;
pub(super) const F_COMMENT: u8 = 0x10;
pub(super) const F_RESERVED: u8 = 0xe0;

pub(super) fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320u32 & mask);
        }
    }
    !crc
}

pub(super) fn checked_slice<'a>(
    src: &'a [u8],
    pos: usize,
    len: usize,
    err_msg: &str,
) -> Result<(&'a [u8], usize), OptionA2Error> {
    let end = pos
        .checked_add(len)
        .filter(|&end| end <= src.len())
        .ok_or_else(|| OptionA2Error::IntegrityMismatch(err_msg.to_string()))?;
    Ok((&src[pos..end], end))
}

fn skip_nul_terminated(src: &[u8], pos: &mut usize, field: &str) -> Result<(), OptionA2Error> {
    while *pos < src.len() {
        let b = src[*pos];
        *pos += 1;
        if b == 0 {
            return Ok(());
        }
    }
    Err(OptionA2Error::IntegrityMismatch(format!(
        "truncated gzip {field} field"
    )))
}

fn parse_gzip_member_header(input: &[u8], member_start: usize) -> Result<usize, OptionA2Error> {
    let (hdr, mut pos) = checked_slice(input, member_start, 10, "truncated gzip member header")?;
    if hdr[0] != GZIP_ID1 || hdr[1] != GZIP_ID2 {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid gzip magic at offset {member_start}: {:02x} {:02x}",
            hdr[0], hdr[1]
        )));
    }
    if hdr[2] != GZIP_CM_DEFLATE {
        return Err(OptionA2Error::InvalidInput(format!(
            "unsupported gzip compression method {} (expected 8/DEFLATE)",
            hdr[2]
        )));
    }
    let flg = hdr[3];
    if (flg & F_RESERVED) != 0 {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid gzip reserved flag bits {flg:#04x}"
        )));
    }

    if (flg & F_EXTRA) != 0 {
        let (xlen_bytes, after_xlen) =
            checked_slice(input, pos, 2, "truncated gzip FEXTRA length")?;
        let xlen = u16::from_le_bytes([xlen_bytes[0], xlen_bytes[1]]) as usize;
        let (_, after_extra) =
            checked_slice(input, after_xlen, xlen, "truncated gzip FEXTRA payload")?;
        pos = after_extra;
    }
    if (flg & F_NAME) != 0 {
        skip_nul_terminated(input, &mut pos, "FNAME")?;
    }
    if (flg & F_COMMENT) != 0 {
        skip_nul_terminated(input, &mut pos, "FCOMMENT")?;
    }
    if (flg & F_HCRC) != 0 {
        let (hcrc_bytes, after_hcrc) = checked_slice(input, pos, 2, "truncated gzip FHCRC")?;
        let expected_hcrc = u16::from_le_bytes([hcrc_bytes[0], hcrc_bytes[1]]);
        let actual_hcrc = (crc32_ieee(&input[member_start..pos]) & 0xffff) as u16;
        if actual_hcrc != expected_hcrc {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "gzip FHCRC mismatch (expected {expected_hcrc:#06x}, got {actual_hcrc:#06x})"
            )));
        }
        pos = after_hcrc;
    }
    Ok(pos)
}

/// Decompress one or more concatenated RFC 1952 gzip members from `input` into a freshly
/// allocated buffer bounded strictly to `max_output_bytes`, verifying header flags, optional
/// `FHCRC`, IEEE CRC-32, and `ISIZE` on every member.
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
    let mut out = Vec::new();
    let mut pos = 0usize;

    while pos < input.len() {
        pos = parse_gzip_member_header(input, pos)?;
        let member_out_start = out.len();
        pos = inflate_member(input, pos, &mut out, max_output_bytes)?;

        let (trailer, after_trailer) =
            checked_slice(input, pos, 8, "truncated gzip CRC32/ISIZE trailer")?;
        let expected_crc = u32::from_le_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]);
        let expected_isize = u32::from_le_bytes([trailer[4], trailer[5], trailer[6], trailer[7]]);
        pos = after_trailer;

        let member_bytes = &out[member_out_start..];
        let actual_crc = crc32_ieee(member_bytes);
        if actual_crc != expected_crc {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "gzip CRC-32 mismatch (expected {expected_crc:#010x}, got {actual_crc:#010x})"
            )));
        }
        let actual_isize = member_bytes.len() as u32;
        if actual_isize != expected_isize {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "gzip ISIZE mismatch (expected {expected_isize}, got {actual_isize})"
            )));
        }
    }

    Ok(out)
}
