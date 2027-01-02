// SPDX-License-Identifier: GPL-3.0-or-later
//! Right-edge Y-plane luma sampling for Auto Pearl/Night theme detection (`PROTOCOL_V1`).

use mzd_protocol::dmabuf::PRESENT_FLAG_RIGHT_EDGE_LUMA;

/// Sample the 4x4 grid near the right edge of the decoded Y plane for Auto Pearl/Night theme
/// detection (`PRESENT_FLAG_RIGHT_EDGE_LUMA | avg_y` when valid, `0` if unavailable).
#[inline]
pub fn sample_nv12_right_edge_luma(y_mem: &[u8], w: usize, h: usize, stride: usize) -> u32 {
    if w < 780 || h < 340 || stride < 780 {
        return 0;
    }
    let Some(min_bytes) = stride.checked_mul(340) else {
        return 0;
    };
    if y_mem.len() < min_bytes {
        return 0;
    }
    const XS: [usize; 4] = [688, 718, 748, 778];
    const YS: [usize; 4] = [150, 210, 270, 330];
    let mut sum = 0u32;
    for &row_y in &YS {
        let row = &y_mem[row_y * stride..row_y * stride + stride];
        for &col_x in &XS {
            sum += u32::from(row[col_x]);
        }
    }
    PRESENT_FLAG_RIGHT_EDGE_LUMA | ((sum + 8) >> 4)
}
