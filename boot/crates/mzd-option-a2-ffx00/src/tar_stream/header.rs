// SPDX-License-Identifier: GPL-3.0-or-later
//! POSIX USTAR header encoding/decoding, checksum verification, and PAX extended header parsing.

#![forbid(unsafe_code)]

use super::TAR_BLOCK;
use crate::OptionA2Error;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

#[derive(Debug, Default)]
pub(super) struct PaxOverrides {
    pub(super) path: Option<String>,
    pub(super) linkpath: Option<String>,
    pub(super) size: Option<u64>,
}

/// Parse a POSIX.1-2001 PAX extended header payload (`<len> <key>=<value>\n`), extracting
/// optional `path`, `linkpath`, and `size` overrides while ignoring benign metadata keys.
pub(super) fn parse_pax_records(raw: &[u8]) -> Result<PaxOverrides, OptionA2Error> {
    let mut out = PaxOverrides::default();
    let mut pos = 0usize;
    while pos < raw.len() {
        let rest = &raw[pos..];
        let Some(sp) = rest.iter().position(|&b| b == b' ') else {
            return Err(OptionA2Error::InvalidInput(
                "malformed PAX header record (missing length space)".to_string(),
            ));
        };
        let len_str = std::str::from_utf8(&rest[..sp])
            .map_err(|_| OptionA2Error::InvalidInput("non-UTF-8 PAX record length".to_string()))?;
        let rec_len: usize = len_str
            .parse()
            .map_err(|_| OptionA2Error::InvalidInput(format!("invalid PAX length `{len_str}`")))?;
        if rec_len <= sp + 2 || rec_len > rest.len() {
            return Err(OptionA2Error::InvalidInput(format!(
                "out-of-bounds PAX record length {rec_len}"
            )));
        }
        let body = &rest[sp + 1..rec_len];
        if !body.ends_with(b"\n") {
            return Err(OptionA2Error::InvalidInput(
                "PAX record missing trailing newline".to_string(),
            ));
        }
        let kv = &body[..body.len() - 1];
        if let Some(eq) = kv.iter().position(|&b| b == b'=') {
            let key = &kv[..eq];
            let val = &kv[eq + 1..];
            match key {
                b"path" => {
                    let s = std::str::from_utf8(val).map_err(|_| {
                        OptionA2Error::InvalidInput("non-UTF-8 PAX path".to_string())
                    })?;
                    out.path = Some(s.to_string());
                }
                b"linkpath" => {
                    let s = std::str::from_utf8(val).map_err(|_| {
                        OptionA2Error::InvalidInput("non-UTF-8 PAX linkpath".to_string())
                    })?;
                    out.linkpath = Some(s.to_string());
                }
                b"size" => {
                    let s = std::str::from_utf8(val).map_err(|_| {
                        OptionA2Error::InvalidInput("non-UTF-8 PAX size".to_string())
                    })?;
                    let sz: u64 = s.parse().map_err(|_| {
                        OptionA2Error::InvalidInput(format!("invalid PAX size `{s}`"))
                    })?;
                    out.size = Some(sz);
                }
                _ => {}
            }
        }
        pos += rec_len;
    }
    Ok(out)
}

/// Fail-closed preflight check verifying `tar_path` is a regular non-symlink non-empty file whose
/// leading 512-byte header passes POSIX tar header checksum validation.
pub fn validate_tar_file_header(tar_path: &Path) -> Result<u64, OptionA2Error> {
    let meta = fs::symlink_metadata(tar_path)
        .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", tar_path.display())))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(OptionA2Error::InvalidInput(format!(
            "tar archive {} must be a regular non-symlink file",
            tar_path.display()
        )));
    }
    if meta.len() < (TAR_BLOCK as u64) || !meta.len().is_multiple_of(TAR_BLOCK as u64) {
        return Err(OptionA2Error::InvalidInput(format!(
            "tar archive {} length {} is not a non-empty 512-byte multiple",
            tar_path.display(),
            meta.len()
        )));
    }
    let mut f = File::open(tar_path)
        .map_err(|e| OptionA2Error::Io(format!("open {}: {e}", tar_path.display())))?;
    let mut hdr = [0u8; TAR_BLOCK];
    f.read_exact(&mut hdr)
        .map_err(|e| OptionA2Error::Io(format!("read header {}: {e}", tar_path.display())))?;
    if hdr.iter().all(|&b| b == 0) {
        return Err(OptionA2Error::InvalidInput(format!(
            "tar archive {} is empty (leading zero block)",
            tar_path.display()
        )));
    }
    verify_tar_header_checksum(&hdr)?;
    Ok(meta.len())
}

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
