// SPDX-License-Identifier: GPL-3.0-or-later
//! POSIX USTAR header encoding/decoding and checksum verification.

#![forbid(unsafe_code)]

use super::TAR_BLOCK;
use crate::OptionA2Error;

fn write_octal(field: &mut [u8], val: u64) -> Result<(), OptionA2Error> {
    let digits = field.len().saturating_sub(1);
    let max_val = if digits >= 21 {
        u64::MAX
    } else {
        (1u64 << (digits * 3)) - 1
    };
    if val > max_val {
        return Err(OptionA2Error::InvalidInput(format!(
            "tar octal field overflow ({val} > {max_val})"
        )));
    }
    let s = format!("{val:0width$o}", width = digits);
    let bytes = s.as_bytes();
    field[..digits].copy_from_slice(&bytes[bytes.len() - digits..]);
    field[digits] = 0;
    Ok(())
}

pub(super) fn build_ustar_header(
    name: &str,
    mode: u32,
    size: u64,
    mtime: u64,
    typeflag: u8,
    linkname: &str,
) -> Result<[u8; TAR_BLOCK], OptionA2Error> {
    let mut hdr = [0u8; TAR_BLOCK];
    let name_bytes = name.as_bytes();
    let link_bytes = linkname.as_bytes();
    let name_len = name_bytes.len().min(100);
    hdr[0..name_len].copy_from_slice(&name_bytes[..name_len]);
    write_octal(&mut hdr[100..108], u64::from(mode & 0o7777))?;
    write_octal(&mut hdr[108..116], 0)?; // uid
    write_octal(&mut hdr[116..124], 0)?; // gid
    write_octal(&mut hdr[124..136], size)?;
    write_octal(&mut hdr[136..148], mtime)?;
    // Checksum placeholder = 8 ASCII spaces
    hdr[148..156].fill(b' ');
    hdr[156] = typeflag;
    let link_len = link_bytes.len().min(100);
    hdr[157..157 + link_len].copy_from_slice(&link_bytes[..link_len]);
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");

    let csum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
    let csum_str = format!("{csum:06o}\0 ");
    hdr[148..156].copy_from_slice(csum_str.as_bytes());
    Ok(hdr)
}

pub(super) fn parse_octal(field: &[u8]) -> Result<u64, OptionA2Error> {
    let s = std::str::from_utf8(field)
        .map_err(|_| OptionA2Error::InvalidInput("non-UTF-8 tar octal field".to_string()))?;
    let trimmed = s.trim_matches(|c: char| c == '\0' || c == ' ');
    if trimmed.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(trimmed, 8)
        .map_err(|_| OptionA2Error::InvalidInput(format!("invalid tar octal `{trimmed}`")))
}

pub(super) fn parse_cstr(field: &[u8]) -> Result<String, OptionA2Error> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    std::str::from_utf8(&field[..end])
        .map(|s| s.to_string())
        .map_err(|_| OptionA2Error::InvalidInput("non-UTF-8 tar header string".to_string()))
}

pub(super) fn verify_tar_header_checksum(hdr: &[u8; TAR_BLOCK]) -> Result<(), OptionA2Error> {
    let expected = parse_octal(&hdr[148..156])?;
    let mut unsigned_sum = 0u64;
    for (idx, &b) in hdr.iter().enumerate() {
        let v = if (148..156).contains(&idx) { b' ' } else { b };
        unsigned_sum += u64::from(v);
    }
    if unsigned_sum != expected {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "tar header checksum mismatch (expected {expected:#o}, computed {unsigned_sum:#o})"
        )));
    }
    Ok(())
}
