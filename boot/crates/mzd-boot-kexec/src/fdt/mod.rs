// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure safe Rust Flattened Device Tree (FDT v17) parser and `/chosen` patcher.
//!
//! Used by `mzd-boot` Fast USB Live-CD Dev Boot to inject `mzd_boot.live_usb=1` (loop guard),
//! optional manifest `cmdline` tokens, and optional `linux,initrd-start` / `linux,initrd-end`
//! properties into the guest kernel's DTB in memory before `SYS_kexec_load`.

#![forbid(unsafe_code)]

mod patch;
#[cfg(test)]
mod tests;

pub use patch::patch_fdt_chosen;

use std::fmt;

/// Big-endian Devicetree Blob magic (`0xd00dfeed`).
pub const FDT_MAGIC: [u8; 4] = [0xd0, 0x0d, 0xfe, 0xed];
/// Minimum FDT v17 header size in bytes.
pub const FDT_HEADER_LEN: usize = 40;
/// Maximum FDT size accepted by `mzd-boot` (`2 MiB`).
pub const FDT_MAX_BYTES: usize = 2 * 1024 * 1024;

pub(super) const FDT_BEGIN_NODE: u32 = 1;
pub(super) const FDT_END_NODE: u32 = 2;
pub(super) const FDT_PROP: u32 = 3;
pub(super) const FDT_NOP: u32 = 4;
pub(super) const FDT_END: u32 = 9;

/// FDT parsing or patching error (fail-closed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FdtError(pub String);

impl fmt::Display for FdtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FdtError {}

#[derive(Debug, Clone, Copy)]
pub(super) struct FdtHeader {
    pub(super) totalsize: usize,
    pub(super) off_dt_struct: usize,
    pub(super) off_dt_strings: usize,
    pub(super) off_mem_rsvmap: usize,
    pub(super) boot_cpuid_phys: u32,
    pub(super) size_dt_strings: usize,
    pub(super) size_dt_struct: usize,
}

pub(super) fn checked_add(a: usize, b: usize, ctx: &str) -> Result<usize, FdtError> {
    a.checked_add(b)
        .ok_or_else(|| FdtError(format!("FDT arithmetic overflow in {ctx}")))
}

pub(super) fn read_be_u32(buf: &[u8], off: usize) -> Result<u32, FdtError> {
    let end = checked_add(off, 4, "read_be_u32")?;
    if end > buf.len() {
        return Err(FdtError(format!(
            "FDT truncated reading u32 at offset {off} (len={})",
            buf.len()
        )));
    }
    Ok(u32::from_be_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
    ]))
}

pub(super) fn read_be_u64(buf: &[u8], off: usize) -> Result<u64, FdtError> {
    let end = checked_add(off, 8, "read_be_u64")?;
    if end > buf.len() {
        return Err(FdtError(format!(
            "FDT truncated reading u64 at offset {off} (len={})",
            buf.len()
        )));
    }
    Ok(u64::from_be_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ]))
}

pub(super) fn align4(v: usize) -> Result<usize, FdtError> {
    v.checked_add(3)
        .map(|n| n & !3)
        .ok_or_else(|| FdtError("FDT alignment overflow".to_string()))
}

pub(super) fn parse_header(dtb: &[u8]) -> Result<FdtHeader, FdtError> {
    if dtb.len() < FDT_HEADER_LEN || dtb.len() > FDT_MAX_BYTES {
        return Err(FdtError(format!(
            "FDT size {} outside [{FDT_HEADER_LEN}, {FDT_MAX_BYTES}]",
            dtb.len()
        )));
    }
    if dtb[..4] != FDT_MAGIC {
        return Err(FdtError("missing FDT magic 0xd00dfeed".to_string()));
    }
    let totalsize = read_be_u32(dtb, 4)? as usize;
    let off_dt_struct = read_be_u32(dtb, 8)? as usize;
    let off_dt_strings = read_be_u32(dtb, 12)? as usize;
    let off_mem_rsvmap = read_be_u32(dtb, 16)? as usize;
    let version = read_be_u32(dtb, 20)?;
    let last_comp_version = read_be_u32(dtb, 24)?;
    let boot_cpuid_phys = read_be_u32(dtb, 28)?;
    let size_dt_strings = read_be_u32(dtb, 32)? as usize;
    let size_dt_struct = read_be_u32(dtb, 36)? as usize;

    if totalsize < FDT_HEADER_LEN || totalsize > dtb.len() {
        return Err(FdtError(format!(
            "invalid FDT totalsize {totalsize} for buffer len {}",
            dtb.len()
        )));
    }
    // Require FDT v17+ since header offset 36 (`size_dt_struct`) is defined in v17.
    if version < 17 || last_comp_version > 17 {
        return Err(FdtError(format!(
            "unsupported FDT version {version} (last_comp={last_comp_version}; require v17+)"
        )));
    }
    if off_dt_struct % 4 != 0 || off_mem_rsvmap % 8 != 0 {
        return Err(FdtError(
            "FDT struct or mem_rsvmap offset is unaligned".to_string(),
        ));
    }
    let struct_end = checked_add(off_dt_struct, size_dt_struct, "struct_end")?;
    let strings_end = checked_add(off_dt_strings, size_dt_strings, "strings_end")?;
    if struct_end > totalsize || strings_end > totalsize || off_mem_rsvmap > totalsize {
        return Err(FdtError("FDT section exceeds totalsize".to_string()));
    }

    Ok(FdtHeader {
        totalsize,
        off_dt_struct,
        off_dt_strings,
        off_mem_rsvmap,
        boot_cpuid_phys,
        size_dt_strings,
        size_dt_struct,
    })
}

pub(super) fn read_cstr(buf: &[u8], off: usize) -> Result<(&str, usize), FdtError> {
    if off >= buf.len() {
        return Err(FdtError(
            "NUL-terminated string offset out of bounds".to_string(),
        ));
    }
    let tail = &buf[off..];
    let nul = tail
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| FdtError("unterminated FDT string".to_string()))?;
    let s = std::str::from_utf8(&tail[..nul])
        .map_err(|e| FdtError(format!("non-UTF-8 FDT string: {e}")))?;
    let consumed = checked_add(nul, 1, "cstr_len")?;
    Ok((s, consumed))
}

pub(super) fn parse_mem_rsvmap(dtb: &[u8], hdr: &FdtHeader) -> Result<Vec<(u64, u64)>, FdtError> {
    let mut out = Vec::new();
    let mut off = hdr.off_mem_rsvmap;
    loop {
        let next_off = checked_add(off, 16, "mem_rsvmap")?;
        if next_off > hdr.totalsize {
            return Err(FdtError("unterminated FDT mem_rsvmap".to_string()));
        }
        let addr = read_be_u64(dtb, off)?;
        let size = read_be_u64(dtb, checked_add(off, 8, "mem_rsvmap_size")?)?;
        off = next_off;
        if addr == 0 && size == 0 {
            break;
        }
        out.push((addr, size));
        if out.len() > 256 {
            return Err(FdtError("excessive FDT mem_rsvmap entries".to_string()));
        }
    }
    Ok(out)
}

pub(super) fn intern_string(strings: &mut Vec<u8>, name: &str) -> Result<u32, FdtError> {
    let needle = name.as_bytes();
    let mut pos = 0usize;
    while pos < strings.len() {
        let end = match strings[pos..].iter().position(|&b| b == 0) {
            Some(rel) => checked_add(pos, rel, "intern_string_end")?,
            None => break,
        };
        if &strings[pos..end] == needle {
            return u32::try_from(pos)
                .map_err(|_| FdtError("strings block offset exceeds u32".to_string()));
        }
        pos = checked_add(end, 1, "intern_string_next")?;
    }
    // Ensure any prior trailing non-NUL garbage cannot concatenate with newly interned name.
    if let Some(&last) = strings.last() {
        if last != 0 {
            strings.push(0);
        }
    }
    let off = strings.len();
    strings.extend_from_slice(needle);
    strings.push(0);
    u32::try_from(off).map_err(|_| FdtError("strings block offset exceeds u32".to_string()))
}

pub(super) fn push_prop(out: &mut Vec<u8>, nameoff: u32, value: &[u8]) -> Result<(), FdtError> {
    let len_u32 =
        u32::try_from(value.len()).map_err(|_| FdtError("property exceeds u32".to_string()))?;
    out.extend_from_slice(&FDT_PROP.to_be_bytes());
    out.extend_from_slice(&len_u32.to_be_bytes());
    out.extend_from_slice(&nameoff.to_be_bytes());
    out.extend_from_slice(value);
    let pad = (4 - (value.len() % 4)) % 4;
    let new_len = checked_add(out.len(), pad, "prop_pad")?;
    out.resize(new_len, 0);
    Ok(())
}

/// Merge existing `/chosen/bootargs` with whitespace-separated tokens from `append_bootargs`
/// without duplicating any token already present.
pub fn merge_bootargs(
    existing: Option<&str>,
    append_bootargs: &[&str],
) -> Result<String, FdtError> {
    let mut tokens: Vec<String> = Vec::new();
    if let Some(raw) = existing {
        for tok in raw.split_whitespace() {
            tokens.push(tok.to_string());
        }
    }
    for group in append_bootargs {
        if group.bytes().any(|b| !(0x20..0x7f).contains(&b)) {
            return Err(FdtError(
                "bootargs contains non-printable ASCII or control characters".to_string(),
            ));
        }
        for tok in group.split_whitespace() {
            if !tokens.iter().any(|t| t == tok) {
                tokens.push(tok.to_string());
            }
        }
    }
    let joined = tokens.join(" ");
    if joined.len() > 2048 {
        return Err(FdtError(format!(
            "patched bootargs too long ({} bytes > 2048)",
            joined.len()
        )));
    }
    Ok(joined)
}

/// Read a raw property value directly under `/chosen` (returns `None` if absent).
pub fn read_chosen_property(dtb: &[u8], prop_name: &str) -> Result<Option<Vec<u8>>, FdtError> {
    let hdr = parse_header(dtb)?;
    let struct_end = checked_add(hdr.off_dt_struct, hdr.size_dt_struct, "read_struct")?;
    let strings_end = checked_add(hdr.off_dt_strings, hdr.size_dt_strings, "read_strings")?;
    let struct_slice = &dtb[hdr.off_dt_struct..struct_end];
    let strings = &dtb[hdr.off_dt_strings..strings_end];

    let mut pos = 0usize;
    let mut depth = 0usize;
    let mut in_chosen = false;

    while pos < struct_slice.len() {
        let token = read_be_u32(struct_slice, pos)?;
        pos = checked_add(pos, 4, "read_token")?;
        match token {
            FDT_BEGIN_NODE => {
                let (name, consumed) = read_cstr(struct_slice, pos)?;
                let padded = align4(consumed)?;
                let name_end = checked_add(pos, padded, "read_name_end")?;
                if name_end > struct_slice.len() {
                    return Err(FdtError("FDT node name exceeds struct block".to_string()));
                }
                depth = checked_add(depth, 1, "read_depth")?;
                if depth == 2 && name == "chosen" {
                    in_chosen = true;
                }
                pos = name_end;
            }
            FDT_END_NODE => {
                if depth == 0 {
                    return Err(FdtError("unbalanced FDT_END_NODE".to_string()));
                }
                if depth == 2 && in_chosen {
                    in_chosen = false;
                }
                depth -= 1;
            }
            FDT_PROP => {
                let len = read_be_u32(struct_slice, pos)? as usize;
                let nameoff =
                    read_be_u32(struct_slice, checked_add(pos, 4, "read_nameoff")?)? as usize;
                pos = checked_add(pos, 8, "read_prop_hdr")?;
                let padded = align4(len)?;
                let prop_end = checked_add(pos, padded, "read_prop_end")?;
                if prop_end > struct_slice.len() {
                    return Err(FdtError("FDT property exceeds struct block".to_string()));
                }
                let val_end = checked_add(pos, len, "read_val_end")?;
                let val = &struct_slice[pos..val_end];
                let (name, _) = read_cstr(strings, nameoff)?;
                pos = prop_end;
                if in_chosen && depth == 2 && name == prop_name {
                    return Ok(Some(val.to_vec()));
                }
            }
            FDT_NOP => {}
            FDT_END => break,
            other => return Err(FdtError(format!("unknown FDT token 0x{other:08x}"))),
        }
    }
    Ok(None)
}

/// Read `/chosen/bootargs` as UTF-8 string (stripping trailing NUL).
pub fn read_chosen_bootargs(dtb: &[u8]) -> Result<Option<String>, FdtError> {
    match read_chosen_property(dtb, "bootargs")? {
        Some(raw) => {
            let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            let s = std::str::from_utf8(&raw[..end])
                .map_err(|e| FdtError(format!("non-UTF-8 bootargs: {e}")))?;
            Ok(Some(s.to_string()))
        }
        None => Ok(None),
    }
}

/// Read a 32-bit big-endian integer property directly under `/chosen`.
pub fn read_chosen_u32(dtb: &[u8], prop_name: &str) -> Result<Option<u32>, FdtError> {
    match read_chosen_property(dtb, prop_name)? {
        Some(raw) if raw.len() == 4 => {
            Ok(Some(u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]])))
        }
        Some(raw) => Err(FdtError(format!(
            "/chosen/{prop_name} has length {} (expected 4)",
            raw.len()
        ))),
        None => Ok(None),
    }
}
