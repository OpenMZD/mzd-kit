// SPDX-License-Identifier: GPL-3.0-or-later
//! Devicetree `/chosen` node patching and canonical FDT v17 blob assembly.

#![forbid(unsafe_code)]

use super::{
    align4, checked_add, intern_string, merge_bootargs, parse_header, parse_mem_rsvmap, push_prop,
    read_be_u32, read_cstr, FdtError, FDT_BEGIN_NODE, FDT_END, FDT_END_NODE, FDT_MAGIC,
    FDT_MAX_BYTES, FDT_NOP, FDT_PROP,
};

struct FdtChosenPatcher<'a> {
    orig_strings: &'a [u8],
    append_bootargs: &'a [&'a str],
    initrd_range: Option<(u32, u32)>,
    new_strings: Vec<u8>,
    new_struct: Vec<u8>,
    depth: usize,
    in_chosen: bool,
    saw_chosen: bool,
    chosen_emitted: bool,
    existing_bootargs: Option<String>,
}

impl<'a> FdtChosenPatcher<'a> {
    fn new(
        orig_strings: &'a [u8],
        struct_len: usize,
        append_bootargs: &'a [&'a str],
        initrd_range: Option<(u32, u32)>,
    ) -> Result<Self, FdtError> {
        Ok(Self {
            orig_strings,
            append_bootargs,
            initrd_range,
            new_strings: orig_strings.to_vec(),
            new_struct: Vec::with_capacity(checked_add(struct_len, 256, "new_struct")?),
            depth: 0,
            in_chosen: false,
            saw_chosen: false,
            chosen_emitted: false,
            existing_bootargs: None,
        })
    }

    fn flush_chosen_if_pending(&mut self) -> Result<(), FdtError> {
        if !self.chosen_emitted {
            emit_chosen_updates(
                &mut self.new_struct,
                &mut self.new_strings,
                self.existing_bootargs.as_deref(),
                self.append_bootargs,
                self.initrd_range,
            )?;
            self.chosen_emitted = true;
        }
        Ok(())
    }

    fn handle_begin_node(&mut self, struct_slice: &[u8], pos: &mut usize) -> Result<(), FdtError> {
        let (name, consumed) = read_cstr(struct_slice, *pos)?;
        let padded = align4(consumed)?;
        let name_end = checked_add(*pos, padded, "node_name_end")?;
        if name_end > struct_slice.len() {
            return Err(FdtError("FDT node name exceeds struct block".to_string()));
        }
        // Devicetree Spec §5.4.1: all properties of `/chosen` MUST precede any child
        // subnode under `/chosen`! Emit patched `/chosen` props before the first child.
        if self.in_chosen && self.depth == 2 {
            self.flush_chosen_if_pending()?;
        }
        self.depth = checked_add(self.depth, 1, "depth_inc")?;
        if self.depth == 2 && name == "chosen" {
            self.in_chosen = true;
            self.saw_chosen = true;
            self.chosen_emitted = false;
            self.existing_bootargs = None;
        }
        self.new_struct
            .extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        self.new_struct
            .extend_from_slice(&struct_slice[*pos..name_end]);
        *pos = name_end;
        Ok(())
    }

    fn handle_end_node(&mut self) -> Result<(), FdtError> {
        if self.depth == 0 {
            return Err(FdtError("unbalanced FDT_END_NODE".to_string()));
        }
        if self.depth == 2 && self.in_chosen {
            self.flush_chosen_if_pending()?;
            self.in_chosen = false;
        } else if self.depth == 1 && !self.saw_chosen {
            // Synthesize `/chosen` right before root node closes.
            self.new_struct
                .extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
            self.new_struct.extend_from_slice(b"chosen\0\0");
            emit_chosen_updates(
                &mut self.new_struct,
                &mut self.new_strings,
                None,
                self.append_bootargs,
                self.initrd_range,
            )?;
            self.new_struct
                .extend_from_slice(&FDT_END_NODE.to_be_bytes());
            self.saw_chosen = true;
        }
        self.depth -= 1;
        self.new_struct
            .extend_from_slice(&FDT_END_NODE.to_be_bytes());
        Ok(())
    }

    fn handle_prop(&mut self, struct_slice: &[u8], pos: &mut usize) -> Result<(), FdtError> {
        let len = read_be_u32(struct_slice, *pos)? as usize;
        let nameoff = read_be_u32(struct_slice, checked_add(*pos, 4, "prop_nameoff")?)? as usize;
        *pos = checked_add(*pos, 8, "prop_hdr")?;
        let padded = align4(len)?;
        let prop_end = checked_add(*pos, padded, "prop_end")?;
        if prop_end > struct_slice.len() {
            return Err(FdtError("FDT property exceeds struct block".to_string()));
        }
        let val_end = checked_add(*pos, len, "prop_val_end")?;
        let val = &struct_slice[*pos..val_end];
        let (prop_name, _) = read_cstr(self.orig_strings, nameoff)?;
        *pos = prop_end;

        if self.in_chosen && self.depth == 2 {
            if prop_name == "bootargs" {
                let end = val.iter().position(|&b| b == 0).unwrap_or(val.len());
                let s = std::str::from_utf8(&val[..end])
                    .map_err(|e| FdtError(format!("non-UTF-8 existing /chosen/bootargs: {e}")))?;
                self.existing_bootargs = Some(s.to_string());
                return Ok(());
            }
            if self.initrd_range.is_some()
                && (prop_name == "linux,initrd-start" || prop_name == "linux,initrd-end")
            {
                return Ok(());
            }
        }
        push_prop(&mut self.new_struct, nameoff as u32, val)
    }
}

fn assemble_fdt_v17_blob(
    boot_cpuid_phys: u32,
    rsvmap: &[(u64, u64)],
    new_struct: &[u8],
    new_strings: &[u8],
) -> Result<Vec<u8>, FdtError> {
    // Reassemble canonical 8-byte-aligned FDT v17 blob:
    // [0..40]: header, [40..48]: zero pad, [48..]: mem_rsvmap, struct block, strings block.
    let off_mem_rsvmap = 48usize;
    let rsvmap_bytes = rsvmap
        .len()
        .checked_add(1)
        .and_then(|n| n.checked_mul(16))
        .ok_or_else(|| FdtError("FDT mem_rsvmap size overflow".to_string()))?;
    let off_dt_struct = checked_add(off_mem_rsvmap, rsvmap_bytes, "off_dt_struct")?;
    let size_dt_struct = new_struct.len();
    let off_dt_strings = checked_add(off_dt_struct, size_dt_struct, "off_dt_strings")?;
    let size_dt_strings = new_strings.len();
    let totalsize = align4(checked_add(off_dt_strings, size_dt_strings, "totalsize")?)?;

    if totalsize > FDT_MAX_BYTES {
        return Err(FdtError(format!(
            "patched FDT size {totalsize} exceeds {FDT_MAX_BYTES}"
        )));
    }

    let mut out = Vec::with_capacity(totalsize);
    out.extend_from_slice(&FDT_MAGIC);
    out.extend_from_slice(&(totalsize as u32).to_be_bytes());
    out.extend_from_slice(&(off_dt_struct as u32).to_be_bytes());
    out.extend_from_slice(&(off_dt_strings as u32).to_be_bytes());
    out.extend_from_slice(&(off_mem_rsvmap as u32).to_be_bytes());
    out.extend_from_slice(&17u32.to_be_bytes()); // version
    out.extend_from_slice(&16u32.to_be_bytes()); // last_comp_version
    out.extend_from_slice(&boot_cpuid_phys.to_be_bytes());
    out.extend_from_slice(&(size_dt_strings as u32).to_be_bytes());
    out.extend_from_slice(&(size_dt_struct as u32).to_be_bytes());
    out.resize(off_mem_rsvmap, 0);

    for &(addr, size) in rsvmap {
        out.extend_from_slice(&addr.to_be_bytes());
        out.extend_from_slice(&size.to_be_bytes());
    }
    out.extend_from_slice(&0u64.to_be_bytes());
    out.extend_from_slice(&0u64.to_be_bytes());

    out.extend_from_slice(new_struct);
    out.extend_from_slice(new_strings);
    out.resize(totalsize, 0);
    Ok(out)
}

fn emit_chosen_updates(
    new_struct: &mut Vec<u8>,
    new_strings: &mut Vec<u8>,
    existing_bootargs: Option<&str>,
    append_bootargs: &[&str],
    initrd_range: Option<(u32, u32)>,
) -> Result<(), FdtError> {
    if existing_bootargs.is_some() || !append_bootargs.is_empty() {
        let merged = merge_bootargs(existing_bootargs, append_bootargs)?;
        let mut val = merged.into_bytes();
        val.push(0);
        let off = intern_string(new_strings, "bootargs")?;
        push_prop(new_struct, off, &val)?;
    }
    if let Some((start, end)) = initrd_range {
        let start_off = intern_string(new_strings, "linux,initrd-start")?;
        push_prop(new_struct, start_off, &start.to_be_bytes())?;
        let end_off = intern_string(new_strings, "linux,initrd-end")?;
        push_prop(new_struct, end_off, &end.to_be_bytes())?;
    }
    Ok(())
}

/// Patch a Devicetree Blob's `/chosen` node in memory:
/// - Appends any non-duplicate tokens from `append_bootargs` to `/chosen/bootargs`.
/// - When `initrd_range` is `Some((start, end))`, sets `/chosen/linux,initrd-start` and
///   `/chosen/linux,initrd-end` as 32-bit big-endian physical addresses.
/// - Strictly obeys Devicetree Spec §5.4.1 by emitting `/chosen` properties BEFORE any
///   child subnodes of `/chosen` (or at `/chosen`'s `FDT_END_NODE` if it has no children).
/// - Creates `/chosen` if absent and preserves all other nodes, properties, and `mem_rsvmap`
///   entries verbatim.
pub fn patch_fdt_chosen(
    dtb: &[u8],
    append_bootargs: &[&str],
    initrd_range: Option<(u32, u32)>,
) -> Result<Vec<u8>, FdtError> {
    if let Some((start, end)) = initrd_range {
        if end <= start {
            return Err(FdtError(format!(
                "invalid initrd range [0x{start:08x}..0x{end:08x})"
            )));
        }
    }

    let hdr = parse_header(dtb)?;
    let rsvmap = parse_mem_rsvmap(dtb, &hdr)?;
    let struct_end = checked_add(hdr.off_dt_struct, hdr.size_dt_struct, "struct_slice")?;
    let strings_end = checked_add(hdr.off_dt_strings, hdr.size_dt_strings, "strings_slice")?;
    let struct_slice = &dtb[hdr.off_dt_struct..struct_end];
    let orig_strings = &dtb[hdr.off_dt_strings..strings_end];

    let mut patcher = FdtChosenPatcher::new(
        orig_strings,
        struct_slice.len(),
        append_bootargs,
        initrd_range,
    )?;
    let mut pos = 0usize;
    let mut saw_end = false;

    while pos < struct_slice.len() {
        let token = read_be_u32(struct_slice, pos)?;
        pos = checked_add(pos, 4, "token")?;
        match token {
            FDT_BEGIN_NODE => patcher.handle_begin_node(struct_slice, &mut pos)?,
            FDT_END_NODE => patcher.handle_end_node()?,
            FDT_PROP => patcher.handle_prop(struct_slice, &mut pos)?,
            FDT_NOP => patcher.new_struct.extend_from_slice(&FDT_NOP.to_be_bytes()),
            FDT_END => {
                if patcher.depth != 0 {
                    return Err(FdtError("FDT_END reached with unclosed nodes".to_string()));
                }
                patcher.new_struct.extend_from_slice(&FDT_END.to_be_bytes());
                saw_end = true;
                break;
            }
            other => return Err(FdtError(format!("unknown FDT token 0x{other:08x}"))),
        }
    }

    if !saw_end || patcher.depth != 0 {
        return Err(FdtError(
            "FDT missing FDT_END or unbalanced tree".to_string(),
        ));
    }

    assemble_fdt_v17_blob(
        hdr.boot_cpuid_phys,
        &rsvmap,
        &patcher.new_struct,
        &patcher.new_strings,
    )
}
