// SPDX-License-Identifier: GPL-3.0-or-later
//! Sparse 25x20 (500-point) `V4L2_CAM_DETAIL` spatial edge/comb diagnostics for `800x480` RGB565 frames.

use crate::shm::{CAM_RG16_HEIGHT, CAM_RG16_WIDTH};

/// Sparse 25x20 (500-point) spatial diagnostics emitted when `MZD_CAMERA_DIAGNOSTICS=1`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DetailMetrics {
    pub samples: u32,
    pub dx_x100: u32,
    pub dy_x100: u32,
    pub dy2_x100: u32,
    pub alternating: u32,
}

#[inline(always)]
fn detail_luma_rgb565(frame: &[u8], off: usize) -> i32 {
    let v = u32::from(u16::from_le_bytes([frame[off], frame[off + 1]]));
    let r = (v >> 11) * 255 / 31;
    let g = ((v >> 5) & 63) * 255 / 63;
    let b = (v & 31) * 255 / 31;
    ((77 * r + 150 * g + 29 * b + 128) >> 8) as i32
}

/// Sparse 25x20 (500-point, 2,000-read) spatial diagnostic sampler for `800x480` RGB565 frames.
///
/// Returns `None` if `bpl` or `frame.len()` is smaller than an `800x480` RGB565 frame.
pub fn compute_detail_metrics_rg16(frame: &[u8], bpl: usize) -> Option<DetailMetrics> {
    let min_bytes = bpl.checked_mul(CAM_RG16_HEIGHT)?;
    if bpl < CAM_RG16_WIDTH * 2 || frame.len() < min_bytes {
        return None;
    }
    let (mut dx, mut dy, mut dy2, mut comb, mut n) = (0u32, 0u32, 0u32, 0u32, 0u32);
    let mut y = 12usize;
    while y < CAM_RG16_HEIGHT - 2 {
        let row_y = y + ((y / 24) & 1);
        if row_y + 2 >= CAM_RG16_HEIGHT {
            break;
        }
        let row_off = row_y * bpl;
        let mut x = 16usize;
        while x < CAM_RG16_WIDTH - 1 {
            let p = row_off + 2 * x;
            let a = detail_luma_rgb565(frame, p);
            let b = detail_luma_rgb565(frame, p + bpl);
            let c = detail_luma_rgb565(frame, p + 2 * bpl);
            dx += (a - detail_luma_rgb565(frame, p + 2)).unsigned_abs();
            dy += (a - b).unsigned_abs();
            dy2 += (a - c).unsigned_abs();
            if (a - c).abs() <= 8 && (a - b).abs() >= 24 && (c - b).abs() >= 24 {
                comb += 1;
            }
            n += 1;
            x += 32;
        }
        y += 24;
    }
    (n > 0).then_some(DetailMetrics {
        samples: n,
        dx_x100: (dx * 100) / n,
        dy_x100: (dy * 100) / n,
        dy2_x100: (dy2 * 100) / n,
        alternating: comb,
    })
}
