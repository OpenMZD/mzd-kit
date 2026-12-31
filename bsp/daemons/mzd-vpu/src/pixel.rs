// SPDX-License-Identifier: GPL-3.0-or-later
//! Right-edge luma sampling and safe NV12 / YUV420p -> BGRA8888 fallback conversion.

use crate::{DST_H, DST_W};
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

#[inline]
fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

#[inline]
fn yuv_delta(u: u8, v: u8) -> (i32, i32, i32) {
    let us = i32::from(u) - 128;
    let vs = i32::from(v) - 128;
    let dr = (vs * 180) >> 7;
    let dg = (us * 44 + vs * 91) >> 7;
    let db = (us * 227) >> 7;
    (dr, dg, db)
}

#[inline]
fn write_bgra(dst: &mut [u8], y: u8, dr: i32, dg: i32, db: i32) {
    let ys = i32::from(y);
    dst[0] = clamp_u8(ys + db);
    dst[1] = clamp_u8(ys - dg);
    dst[2] = clamp_u8(ys + dr);
    dst[3] = 255;
}

/// Convert `800x480` NV12 (semi-planar interleaved UV) to BGRA8888 for the SHM fallback surface.
pub fn nv12_to_bgra(
    y_plane: &[u8],
    uv_plane: &[u8],
    y_stride: usize,
    uv_stride: usize,
    dst_bgra: &mut [u8],
) {
    if y_stride < DST_W
        || uv_stride < DST_W
        || y_plane.len() < DST_H * y_stride
        || uv_plane.len() < (DST_H / 2) * uv_stride
        || dst_bgra.len() < DST_W * DST_H * 4
    {
        return;
    }
    let row_bytes = DST_W * 4;
    for dy in (0..DST_H).step_by(2) {
        let y0 = &y_plane[dy * y_stride..dy * y_stride + DST_W];
        let y1 = &y_plane[(dy + 1) * y_stride..(dy + 1) * y_stride + DST_W];
        let uv = &uv_plane[(dy >> 1) * uv_stride..(dy >> 1) * uv_stride + DST_W];
        let (d0, d1) = dst_bgra[dy * row_bytes..(dy + 2) * row_bytes].split_at_mut(row_bytes);

        for x in (0..DST_W).step_by(2) {
            let (dr, dg, db) = yuv_delta(uv[x], uv[x + 1]);
            let o = x * 4;
            write_bgra(&mut d0[o..o + 4], y0[x], dr, dg, db);
            write_bgra(&mut d0[o + 4..o + 8], y0[x + 1], dr, dg, db);
            write_bgra(&mut d1[o..o + 4], y1[x], dr, dg, db);
            write_bgra(&mut d1[o + 4..o + 8], y1[x + 1], dr, dg, db);
        }
    }
}

/// Convert `800x480` planar YUV420p (`YU12`) to BGRA8888 for the SHM fallback surface.
pub fn yuv420_to_bgra(
    y_plane: &[u8],
    u_plane: &[u8],
    v_plane: &[u8],
    y_stride: usize,
    uv_stride: usize,
    dst_bgra: &mut [u8],
) {
    let half_w = DST_W / 2;
    let half_h = DST_H / 2;
    if y_stride < DST_W
        || uv_stride < half_w
        || y_plane.len() < DST_H * y_stride
        || u_plane.len() < half_h * uv_stride
        || v_plane.len() < half_h * uv_stride
        || dst_bgra.len() < DST_W * DST_H * 4
    {
        return;
    }
    let row_bytes = DST_W * 4;
    for dy in (0..DST_H).step_by(2) {
        let y0 = &y_plane[dy * y_stride..dy * y_stride + DST_W];
        let y1 = &y_plane[(dy + 1) * y_stride..(dy + 1) * y_stride + DST_W];
        let ur = &u_plane[(dy >> 1) * uv_stride..(dy >> 1) * uv_stride + half_w];
        let vr = &v_plane[(dy >> 1) * uv_stride..(dy >> 1) * uv_stride + half_w];
        let (d0, d1) = dst_bgra[dy * row_bytes..(dy + 2) * row_bytes].split_at_mut(row_bytes);

        for hx in 0..half_w {
            let (dr, dg, db) = yuv_delta(ur[hx], vr[hx]);
            let x = hx * 2;
            let o = x * 4;
            write_bgra(&mut d0[o..o + 4], y0[x], dr, dg, db);
            write_bgra(&mut d0[o + 4..o + 8], y0[x + 1], dr, dg, db);
            write_bgra(&mut d1[o..o + 4], y1[x], dr, dg, db);
            write_bgra(&mut d1[o + 4..o + 8], y1[x + 1], dr, dg, db);
        }
    }
}
