// SPDX-License-Identifier: GPL-3.0-or-later
//! Pre-rasterized proportional Inter 4-bit antialiased glyph atlas (SIL OFL 1.1),
//! loaded from the compact `assets/inter-atlas.mzf4` binary asset (`include_bytes!`).
//!
//! Binary layout (`70,789` bytes, little-endian):
//! - `0..8`: header `[b"MZF4", strike_count (7), glyphs_per_strike (96), 0, 0]`
//! - `8..6056`: `7 * 96` packed 9-byte `GlyphMetric` records
//!   (`[data_offset: u32 LE, width: u8, height: u8, bearing_x: i8, bearing_y: i8, advance_x: u8]`)
//! - `6056..70789`: 4-bit packed antialiased alpha nibbles (`64,733` bytes, high nibble first)

#![forbid(unsafe_code)]

const HEADER_BYTES: usize = 8;
const STRIKE_COUNT: usize = 7;
const GLYPHS_PER_STRIKE: usize = 96;
const GLYPH_RECORD_BYTES: usize = 9;
const METRICS_BYTES: usize = STRIKE_COUNT * GLYPHS_PER_STRIKE * GLYPH_RECORD_BYTES;
const ALPHA_OFFSET: usize = HEADER_BYTES + METRICS_BYTES;

static ATLAS_BIN: &[u8] = include_bytes!("../assets/inter-atlas.mzf4");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlyphMetric {
    pub data_offset: u32,
    pub width: u8,
    pub height: u8,
    pub bearing_x: i8,
    pub bearing_y: i8,
    pub advance_x: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FontStrike {
    pub px: u8,
    strike_idx: u8,
}

impl FontStrike {
    const fn new(px: u8, strike_idx: u8) -> Self {
        Self { px, strike_idx }
    }

    #[inline]
    const fn glyph_at(&self, idx: usize) -> GlyphMetric {
        assert!(idx < GLYPHS_PER_STRIKE, "glyph index out of bounds");
        let pos = HEADER_BYTES
            + ((self.strike_idx as usize) * GLYPHS_PER_STRIKE + idx) * GLYPH_RECORD_BYTES;
        GlyphMetric {
            data_offset: u32::from_le_bytes([
                ATLAS_BIN[pos],
                ATLAS_BIN[pos + 1],
                ATLAS_BIN[pos + 2],
                ATLAS_BIN[pos + 3],
            ]),
            width: ATLAS_BIN[pos + 4],
            height: ATLAS_BIN[pos + 5],
            bearing_x: ATLAS_BIN[pos + 6] as i8,
            bearing_y: ATLAS_BIN[pos + 7] as i8,
            advance_x: ATLAS_BIN[pos + 8],
        }
    }

    #[inline]
    pub fn glyph(&self, ch: char) -> GlyphMetric {
        self.glyph_at(glyph_index(ch))
    }
}

pub fn glyph_index(ch: char) -> usize {
    let cp = ch as u32;
    if (0x20..=0x7e).contains(&cp) {
        (cp - 0x20) as usize
    } else if cp == 0x00b7 {
        95
    } else {
        (b'?' - 0x20) as usize
    }
}

#[inline]
pub fn atlas_alpha4() -> &'static [u8] {
    &ATLAS_BIN[ALPHA_OFFSET..]
}

pub const INTER_REG_22: FontStrike = FontStrike::new(22, 0);
pub const INTER_REG_24: FontStrike = FontStrike::new(24, 1);
pub const INTER_REG_26: FontStrike = FontStrike::new(26, 2);
pub const INTER_BOLD_22: FontStrike = FontStrike::new(22, 3);
pub const INTER_BOLD_24: FontStrike = FontStrike::new(24, 4);
pub const INTER_BOLD_26: FontStrike = FontStrike::new(26, 5);
pub const INTER_BOLD_28: FontStrike = FontStrike::new(28, 6);

// Compile-time validation of header magic, strike geometry, and every glyph nibble range.
const _: () = {
    assert!(ATLAS_BIN.len() > ALPHA_OFFSET);
    assert!(ATLAS_BIN[0] == b'M');
    assert!(ATLAS_BIN[1] == b'Z');
    assert!(ATLAS_BIN[2] == b'F');
    assert!(ATLAS_BIN[3] == b'4');
    assert!(ATLAS_BIN[4] as usize == STRIKE_COUNT);
    assert!(ATLAS_BIN[5] as usize == GLYPHS_PER_STRIKE);
    let alpha_len = ATLAS_BIN.len() - ALPHA_OFFSET;
    let mut s = 0usize;
    while s < STRIKE_COUNT {
        let strike = FontStrike::new(0, s as u8);
        let mut idx = 0usize;
        while idx < GLYPHS_PER_STRIKE {
            let g = strike.glyph_at(idx);
            let nibble_bytes = ((g.width as usize) * (g.height as usize)).div_ceil(2);
            assert!((g.data_offset as usize) + nibble_bytes <= alpha_len);
            idx += 1;
        }
        s += 1;
    }
};

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_boot_kexec::sha256::Sha256;

    fn fnv1a64(bytes: &[u8]) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h
    }

    #[test]
    fn binary_atlas_matches_golden_sha256_and_bit_exact_render() {
        assert_eq!(
            Sha256::hash_bytes(ATLAS_BIN).to_hex(),
            "81f9d68648d4e10422522ef6efd529cd2bd5861fc985a5f7a3ceab97a79e16db"
        );
        let alpha = atlas_alpha4();
        assert_eq!(fnv1a64(alpha), 0x54ed_6cdf_78ea_5bb8);

        let strikes = [
            &INTER_REG_22,
            &INTER_REG_24,
            &INTER_REG_26,
            &INTER_BOLD_22,
            &INTER_BOLD_24,
            &INTER_BOLD_26,
            &INTER_BOLD_28,
        ];
        let mut pixels = vec![0u8; 800 * 480];
        let mut row_y = 32i32;
        for strike in strikes {
            let mut pen_x = 4i32;
            for idx in 0..GLYPHS_PER_STRIKE {
                let ch = if idx == 95 {
                    '\u{00b7}'
                } else {
                    char::from((0x20 + idx) as u8)
                };
                let g = strike.glyph(ch);
                let gw = usize::from(g.width);
                let gh = usize::from(g.height);
                let gx0 = pen_x + i32::from(g.bearing_x);
                let gy0 = row_y - i32::from(g.bearing_y);
                let base = g.data_offset as usize;
                let mut p_idx = 0usize;
                for py in 0..gh {
                    for px in 0..gw {
                        let byte = alpha[base + (p_idx >> 1)];
                        let a4 = if (p_idx & 1) == 0 {
                            byte >> 4
                        } else {
                            byte & 0x0f
                        };
                        if a4 > 0 {
                            let x = gx0 + px as i32;
                            let y = gy0 + py as i32;
                            if (0..800).contains(&x) && (0..480).contains(&y) {
                                pixels[(y as usize) * 800 + (x as usize)] ^= a4 * 17;
                            }
                        }
                        p_idx += 1;
                    }
                }
                pen_x += i32::from(g.advance_x);
                if pen_x > 760 {
                    pen_x = 4;
                    row_y += i32::from(strike.px);
                }
            }
            row_y += i32::from(strike.px) + 6;
        }
        assert_eq!(fnv1a64(&pixels), 0x4d81_7874_2d07_a774);
    }
}
