// SPDX-License-Identifier: GPL-3.0-or-later
//! RFC 1951 DEFLATE LSB bit-reader and canonical Huffman table decoder.

#![forbid(unsafe_code)]

use crate::OptionA2Error;
use crate::gzip::checked_slice;

const FAST_BITS: usize = 9;
const FAST_SIZE: usize = 1 << FAST_BITS;
const FAST_MASK: u32 = (FAST_SIZE as u32) - 1;
const MAX_HUFF_BITS: usize = 15;

fn bit_reverse(mut v: u32, bits: usize) -> usize {
    let mut out = 0u32;
    for _ in 0..bits {
        out = (out << 1) | (v & 1);
        v >>= 1;
    }
    out as usize
}

pub(super) struct BitReader<'a> {
    src: &'a [u8],
    pub(super) pos: usize,
    bit_buf: u64,
    bit_cnt: u32,
}

impl<'a> BitReader<'a> {
    pub(super) fn new(src: &'a [u8], pos: usize) -> Self {
        Self {
            src,
            pos,
            bit_buf: 0,
            bit_cnt: 0,
        }
    }

    fn refill(&mut self, need: u32) {
        while self.bit_cnt < need && self.pos < self.src.len() {
            self.bit_buf |= u64::from(self.src[self.pos]) << self.bit_cnt;
            self.pos += 1;
            self.bit_cnt += 8;
        }
    }

    pub(super) fn read_bits(&mut self, n: u32) -> Result<u32, OptionA2Error> {
        if n == 0 {
            return Ok(0);
        }
        self.refill(n);
        if self.bit_cnt < n {
            return Err(OptionA2Error::IntegrityMismatch(
                "truncated DEFLATE bitstream".to_string(),
            ));
        }
        let val = (self.bit_buf & ((1u64 << n) - 1)) as u32;
        self.bit_buf >>= n;
        self.bit_cnt -= n;
        Ok(val)
    }

    /// Discard partial bits to the next byte boundary and rewind any whole pre-buffered bytes
    /// back into `self.pos` so subsequent byte-aligned reads (stored blocks / gzip trailer) are exact.
    pub(super) fn align_to_byte(&mut self) {
        let drop_bits = self.bit_cnt & 7;
        self.bit_buf >>= drop_bits;
        self.bit_cnt -= drop_bits;
        let whole_bytes = (self.bit_cnt / 8) as usize;
        self.pos = self.pos.saturating_sub(whole_bytes);
        self.bit_buf = 0;
        self.bit_cnt = 0;
    }

    pub(super) fn read_u16_le_aligned(&mut self) -> Result<u16, OptionA2Error> {
        debug_assert_eq!(self.bit_cnt, 0);
        let (hdr, end) = checked_slice(
            self.src,
            self.pos,
            2,
            "truncated DEFLATE stored block header",
        )?;
        self.pos = end;
        Ok(u16::from_le_bytes([hdr[0], hdr[1]]))
    }

    pub(super) fn read_slice_aligned(&mut self, len: usize) -> Result<&'a [u8], OptionA2Error> {
        debug_assert_eq!(self.bit_cnt, 0);
        let (s, end) = checked_slice(
            self.src,
            self.pos,
            len,
            "truncated DEFLATE stored block payload",
        )?;
        self.pos = end;
        Ok(s)
    }
}

pub(super) struct HuffmanTree {
    max_bits: usize,
    counts: [u16; MAX_HUFF_BITS + 1],
    first_code: [u32; MAX_HUFF_BITS + 1],
    first_sym: [u16; MAX_HUFF_BITS + 1],
    symbols: Vec<u16>,
    /// 9-bit LSB-indexed lookup table (`(sym << 4) | len`; `0` = code > 9 bits or invalid).
    fast: Vec<u16>,
}

impl HuffmanTree {
    pub(super) fn from_lengths(lengths: &[u8], allow_empty: bool) -> Result<Self, OptionA2Error> {
        let mut counts = [0u16; MAX_HUFF_BITS + 1];
        let mut max_bits = 0usize;
        let mut total_syms = 0usize;

        for &len in lengths {
            let l = usize::from(len);
            if l > MAX_HUFF_BITS {
                return Err(OptionA2Error::IntegrityMismatch(format!(
                    "DEFLATE Huffman code length {l} exceeds {MAX_HUFF_BITS}"
                )));
            }
            if l > 0 {
                counts[l] = counts[l].saturating_add(1);
                max_bits = max_bits.max(l);
                total_syms += 1;
            }
        }

        if total_syms == 0 {
            if allow_empty {
                return Ok(Self {
                    max_bits: 0,
                    counts,
                    first_code: [0; MAX_HUFF_BITS + 1],
                    first_sym: [0; MAX_HUFF_BITS + 1],
                    symbols: Vec::new(),
                    fast: vec![0u16; FAST_SIZE],
                });
            }
            return Err(OptionA2Error::IntegrityMismatch(
                "empty DEFLATE Huffman tree".to_string(),
            ));
        }

        // Verify Kraft inequality: never over-subscribed (`left < 0`); allow single-symbol
        // length-1 trees permitted by RFC 1951 (e.g. blocks with 1 distance symbol).
        let mut left: i32 = 1;
        for &c in &counts[1..=MAX_HUFF_BITS] {
            left = (left << 1) - i32::from(c);
            if left < 0 {
                return Err(OptionA2Error::IntegrityMismatch(
                    "over-subscribed DEFLATE Huffman tree".to_string(),
                ));
            }
        }
        if left > 0 && !(total_syms == 1 && max_bits == 1) {
            return Err(OptionA2Error::IntegrityMismatch(
                "incomplete DEFLATE Huffman tree".to_string(),
            ));
        }

        let mut first_code = [0u32; MAX_HUFF_BITS + 1];
        let mut first_sym = [0u16; MAX_HUFF_BITS + 1];
        let mut code = 0u32;
        let mut sym_off = 0u16;
        for bits in 1..=max_bits {
            code = (code + u32::from(counts[bits - 1])) << 1;
            first_code[bits] = code;
            first_sym[bits] = sym_off;
            sym_off = sym_off.saturating_add(counts[bits]);
        }

        let mut next_sym = first_sym;
        let mut next_code = first_code;
        let mut symbols = vec![0u16; total_syms];
        let mut fast = vec![0u16; FAST_SIZE];

        for (sym, &len_u8) in lengths.iter().enumerate() {
            let len = usize::from(len_u8);
            if len == 0 {
                continue;
            }
            let idx = usize::from(next_sym[len]);
            symbols[idx] = sym as u16;
            next_sym[len] += 1;

            let c = next_code[len];
            next_code[len] += 1;
            if len <= FAST_BITS {
                let rev = bit_reverse(c, len);
                let packed = ((sym as u16) << 4) | (len as u16);
                let step = 1usize << len;
                let mut slot = rev;
                while slot < FAST_SIZE {
                    fast[slot] = packed;
                    slot += step;
                }
            }
        }

        Ok(Self {
            max_bits,
            counts,
            first_code,
            first_sym,
            symbols,
            fast,
        })
    }

    pub(super) fn fixed_lit_len() -> Self {
        let mut lens = [0u8; 288];
        lens[0..=143].fill(8);
        lens[144..=255].fill(9);
        lens[256..=279].fill(7);
        lens[280..=287].fill(8);
        Self::from_lengths(&lens, false).expect("RFC 1951 fixed literal/length tree is valid")
    }

    pub(super) fn fixed_dist() -> Self {
        let lens = [5u8; 32];
        Self::from_lengths(&lens, false).expect("RFC 1951 fixed distance tree is valid")
    }

    pub(super) fn decode(&self, br: &mut BitReader<'_>) -> Result<u16, OptionA2Error> {
        if self.max_bits == 0 {
            return Err(OptionA2Error::IntegrityMismatch(
                "DEFLATE decode attempted on empty Huffman tree".to_string(),
            ));
        }
        br.refill(FAST_BITS as u32);
        if br.bit_cnt >= FAST_BITS as u32 {
            let entry = self.fast[(br.bit_buf as u32 & FAST_MASK) as usize];
            if entry != 0 {
                let len = u32::from(entry & 0x0f);
                br.bit_buf >>= len;
                br.bit_cnt -= len;
                return Ok(entry >> 4);
            }
        }
        let mut code = 0u32;
        for len in 1..=self.max_bits {
            code = (code << 1) | br.read_bits(1)?;
            let count = u32::from(self.counts[len]);
            if count > 0 && code >= self.first_code[len] {
                let diff = code - self.first_code[len];
                if diff < count {
                    let idx = usize::from(self.first_sym[len]) + (diff as usize);
                    return Ok(self.symbols[idx]);
                }
            }
        }
        Err(OptionA2Error::IntegrityMismatch(
            "invalid DEFLATE Huffman code".to_string(),
        ))
    }
}
