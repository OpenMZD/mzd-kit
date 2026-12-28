// SPDX-License-Identifier: GPL-3.0-or-later
//! RFC 1951 DEFLATE block inflater (stored, fixed Huffman, and dynamic Huffman blocks).

#![forbid(unsafe_code)]

use crate::OptionA2Error;
use crate::gzip::huffman::{BitReader, HuffmanTree};

const CL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];

const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];

const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn decode_huffman_block(
    br: &mut BitReader<'_>,
    lit_tree: &HuffmanTree,
    dist_tree: &HuffmanTree,
    out: &mut Vec<u8>,
    member_out_start: usize,
    max_output_bytes: usize,
) -> Result<(), OptionA2Error> {
    loop {
        let sym = lit_tree.decode(br)?;
        if sym < 256 {
            if out.len() >= max_output_bytes {
                return Err(OptionA2Error::InvalidInput(format!(
                    "gzip stream exceeds maximum uncompressed limit ({max_output_bytes} bytes)"
                )));
            }
            out.push(sym as u8);
        } else if sym == 256 {
            return Ok(());
        } else if sym <= 285 {
            let lidx = usize::from(sym - 257);
            let extra = u32::from(LEN_EXTRA[lidx]);
            let length = usize::from(LEN_BASE[lidx]) + (br.read_bits(extra)? as usize);

            let dsym = dist_tree.decode(br)?;
            if dsym >= 30 {
                return Err(OptionA2Error::IntegrityMismatch(format!(
                    "invalid DEFLATE distance symbol {dsym}"
                )));
            }
            let didx = usize::from(dsym);
            let dextra = u32::from(DIST_EXTRA[didx]);
            let dist = usize::from(DIST_BASE[didx]) + (br.read_bits(dextra)? as usize);
            let avail = out.len().saturating_sub(member_out_start);
            if dist == 0 || dist > avail {
                return Err(OptionA2Error::IntegrityMismatch(format!(
                    "DEFLATE back-reference distance {dist} exceeds available window {avail}"
                )));
            }
            let new_len = out.len().checked_add(length).ok_or_else(|| {
                OptionA2Error::InvalidInput("gzip output length overflow".to_string())
            })?;
            if new_len > max_output_bytes {
                return Err(OptionA2Error::InvalidInput(format!(
                    "gzip stream exceeds maximum uncompressed limit ({max_output_bytes} bytes)"
                )));
            }
            let start = out.len() - dist;
            if dist >= length {
                out.extend_from_within(start..start + length);
            } else {
                out.reserve(length);
                for i in 0..length {
                    let b = out[start + i];
                    out.push(b);
                }
            }
        } else {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "invalid DEFLATE literal/length symbol {sym}"
            )));
        }
    }
}

fn decode_stored_block(
    br: &mut BitReader<'_>,
    out: &mut Vec<u8>,
    max_output_bytes: usize,
) -> Result<(), OptionA2Error> {
    br.align_to_byte();
    let len = br.read_u16_le_aligned()?;
    let nlen = br.read_u16_le_aligned()?;
    if (len ^ nlen) != 0xffff {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "DEFLATE stored block len/nlen mismatch ({len:#x} vs {nlen:#x})"
        )));
    }
    let raw = br.read_slice_aligned(usize::from(len))?;
    let new_len = out
        .len()
        .checked_add(raw.len())
        .ok_or_else(|| OptionA2Error::InvalidInput("gzip output length overflow".to_string()))?;
    if new_len > max_output_bytes {
        return Err(OptionA2Error::InvalidInput(format!(
            "gzip stream exceeds maximum uncompressed limit ({max_output_bytes} bytes)"
        )));
    }
    out.extend_from_slice(raw);
    Ok(())
}

fn append_code_length_repeat(
    all_lens: &mut Vec<u8>,
    total_codes: usize,
    rep: usize,
    val: u8,
    err_msg: &str,
) -> Result<(), OptionA2Error> {
    let next_len = all_lens
        .len()
        .checked_add(rep)
        .filter(|&n| n <= total_codes)
        .ok_or_else(|| OptionA2Error::IntegrityMismatch(err_msg.to_string()))?;
    all_lens.resize(next_len, val);
    Ok(())
}

fn decode_dynamic_trees(
    br: &mut BitReader<'_>,
) -> Result<(HuffmanTree, HuffmanTree), OptionA2Error> {
    let hlit = (br.read_bits(5)? as usize) + 257;
    let hdist = (br.read_bits(5)? as usize) + 1;
    let hclen = (br.read_bits(4)? as usize) + 4;
    if hlit > 286 || hdist > 32 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "invalid DEFLATE dynamic header counts (hlit={hlit}, hdist={hdist})"
        )));
    }
    let mut cl_lens = [0u8; 19];
    for &slot in &CL_ORDER[..hclen] {
        cl_lens[slot] = br.read_bits(3)? as u8;
    }
    let cl_tree = HuffmanTree::from_lengths(&cl_lens, false)?;
    let total_codes = hlit + hdist;
    let mut all_lens = Vec::with_capacity(total_codes);
    while all_lens.len() < total_codes {
        let sym = cl_tree.decode(br)?;
        match sym {
            0..=15 => all_lens.push(sym as u8),
            16 => {
                let Some(&prev) = all_lens.last() else {
                    return Err(OptionA2Error::IntegrityMismatch(
                        "DEFLATE repeat-prev (16) with no previous code length".to_string(),
                    ));
                };
                let rep = (br.read_bits(2)? as usize) + 3;
                append_code_length_repeat(
                    &mut all_lens,
                    total_codes,
                    rep,
                    prev,
                    "DEFLATE code-length repeat (16) overflows header",
                )?;
            }
            17 => {
                let rep = (br.read_bits(3)? as usize) + 3;
                append_code_length_repeat(
                    &mut all_lens,
                    total_codes,
                    rep,
                    0,
                    "DEFLATE zero-repeat (17) overflows header",
                )?;
            }
            18 => {
                let rep = (br.read_bits(7)? as usize) + 11;
                append_code_length_repeat(
                    &mut all_lens,
                    total_codes,
                    rep,
                    0,
                    "DEFLATE zero-repeat (18) overflows header",
                )?;
            }
            other => {
                return Err(OptionA2Error::IntegrityMismatch(format!(
                    "invalid DEFLATE code-length symbol {other}"
                )));
            }
        }
    }
    if all_lens[256] == 0 {
        return Err(OptionA2Error::IntegrityMismatch(
            "DEFLATE dynamic block missing EOB (256) code".to_string(),
        ));
    }
    let lit_tree = HuffmanTree::from_lengths(&all_lens[..hlit], false)?;
    let dist_tree = HuffmanTree::from_lengths(&all_lens[hlit..], true)?;
    Ok((lit_tree, dist_tree))
}

pub(super) fn inflate_member(
    src: &[u8],
    start_pos: usize,
    out: &mut Vec<u8>,
    max_output_bytes: usize,
) -> Result<usize, OptionA2Error> {
    let member_out_start = out.len();
    let mut br = BitReader::new(src, start_pos);

    loop {
        let bfinal = br.read_bits(1)?;
        let btype = br.read_bits(2)?;
        match btype {
            0 => decode_stored_block(&mut br, out, max_output_bytes)?,
            1 => {
                let lit_tree = HuffmanTree::fixed_lit_len();
                let dist_tree = HuffmanTree::fixed_dist();
                decode_huffman_block(
                    &mut br,
                    &lit_tree,
                    &dist_tree,
                    out,
                    member_out_start,
                    max_output_bytes,
                )?;
            }
            2 => {
                let (lit_tree, dist_tree) = decode_dynamic_trees(&mut br)?;
                decode_huffman_block(
                    &mut br,
                    &lit_tree,
                    &dist_tree,
                    out,
                    member_out_start,
                    max_output_bytes,
                )?;
            }
            other => {
                return Err(OptionA2Error::IntegrityMismatch(format!(
                    "invalid DEFLATE block type {other}"
                )));
            }
        }
        if bfinal == 1 {
            break;
        }
    }

    br.align_to_byte();
    Ok(br.pos)
}
