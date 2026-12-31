// SPDX-License-Identifier: GPL-3.0-or-later
//! CPU pixel math for `mzd-cam`: BT.601 studio-range YUV422 -> RGB565 LUT converter and
//! `V4L2_CAM_DETAIL` 25x20 (500-point) sparse spatial edge/comb diagnostics.

use crate::shm::{CAM_RG16_HEIGHT, CAM_RG16_WIDTH};

/// Precomputed BT.601 studio-range (Y 16..235, Cb/Cr 16..240) -> RGB565 lookup tables.
pub struct CamYuvLut {
    y_tab: [i32; 256],
    rv_tab: [i32; 256],
    gu_tab: [i32; 256],
    gv_tab: [i32; 256],
    bu_tab: [i32; 256],
}

impl CamYuvLut {
    pub fn new() -> Self {
        let mut y_tab = [0i32; 256];
        let mut rv_tab = [0i32; 256];
        let mut gu_tab = [0i32; 256];
        let mut gv_tab = [0i32; 256];
        let mut bu_tab = [0i32; 256];
        for i in 0..256 {
            let y = (i as i32 - 16).max(0);
            let d = i as i32 - 128;
            y_tab[i] = 298 * y + 128;
            rv_tab[i] = 409 * d;
            gu_tab[i] = -100 * d;
            gv_tab[i] = -208 * d;
            bu_tab[i] = 516 * d;
        }
        Self {
            y_tab,
            rv_tab,
            gu_tab,
            gv_tab,
            bu_tab,
        }
    }

    #[inline(always)]
    pub fn yuv_to_rgb565(&self, y: u8, u: u8, v: u8) -> u16 {
        let c = self.y_tab[usize::from(y)];
        let r = ((c + self.rv_tab[usize::from(v)]) >> 8).clamp(0, 255) as u16;
        let g = ((c + self.gu_tab[usize::from(u)] + self.gv_tab[usize::from(v)]) >> 8).clamp(0, 255)
            as u16;
        let b = ((c + self.bu_tab[usize::from(u)]) >> 8).clamp(0, 255) as u16;
        ((r & 0xF8) << 8) | ((g & 0xFC) << 3) | (b >> 3)
    }

    /// Convert one packed YUV422 row (`UYVY` or `YUYV`, `2 * dst.len()` bytes) into RGB565.
    pub fn convert_yuv422_row_to_rgb565(&self, src: &[u8], dst: &mut [u16], is_yuyv: bool) {
        let width = dst.len();
        let pairs = width / 2;
        if is_yuyv {
            for p in 0..pairs {
                let s = p * 4;
                dst[p * 2] = self.yuv_to_rgb565(src[s], src[s + 1], src[s + 3]);
                dst[p * 2 + 1] = self.yuv_to_rgb565(src[s + 2], src[s + 1], src[s + 3]);
            }
        } else {
            for p in 0..pairs {
                let s = p * 4;
                dst[p * 2] = self.yuv_to_rgb565(src[s + 1], src[s], src[s + 2]);
                dst[p * 2 + 1] = self.yuv_to_rgb565(src[s + 3], src[s], src[s + 2]);
            }
        }
        if (width & 1) != 0 {
            let tail = pairs * 4;
            let y_last = if is_yuyv { src[tail] } else { src[tail + 1] };
            dst[width - 1] = self.yuv_to_rgb565(y_last, 128, 128);
        }
    }
}

impl Default for CamYuvLut {
    fn default() -> Self {
        Self::new()
    }
}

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

fn sample_sparse_grid<F>(
    width: usize,
    height: usize,
    bpl: usize,
    x_step: usize,
    luma_at: F,
) -> Option<DetailMetrics>
where
    F: Fn(usize) -> i32,
{
    if width < 64 || height < 24 || bpl < width.checked_mul(2)? {
        return None;
    }
    let (mut dx, mut dy, mut dy2, mut comb, mut n) = (0u32, 0u32, 0u32, 0u32, 0u32);
    let mut y = 12usize;
    while y < height - 2 {
        let row_y = y + ((y / 24) & 1);
        if row_y + 2 >= height {
            break;
        }
        let row_off = row_y * bpl;
        let mut x = 16usize;
        while x < width - 1 {
            let p = row_off + 2 * x;
            let a = luma_at(p);
            let b = luma_at(p + bpl);
            let c = luma_at(p + 2 * bpl);
            dx += (a - luma_at(p + 2)).unsigned_abs();
            dy += (a - b).unsigned_abs();
            dy2 += (a - c).unsigned_abs();
            if (a - c).abs() <= 8 && (a - b).abs() >= 24 && (c - b).abs() >= 24 {
                comb += 1;
            }
            n += 1;
            x += x_step;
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

/// Sparse 25x20 (500-point, 2,000-read) spatial diagnostic sampler for `800x480` RGB565 frames.
///
/// Returns `None` if `bpl` or `frame.len()` is smaller than an `800x480` RGB565 frame.
pub fn compute_detail_metrics_rg16(frame: &[u8], bpl: usize) -> Option<DetailMetrics> {
    let min_bytes = bpl.checked_mul(CAM_RG16_HEIGHT)?;
    if bpl < CAM_RG16_WIDTH * 2 || frame.len() < min_bytes {
        return None;
    }
    sample_sparse_grid(CAM_RG16_WIDTH, CAM_RG16_HEIGHT, bpl, 32, |off| {
        detail_luma_rgb565(frame, off)
    })
}

/// Sparse 25x20 (500-point, 2,000-read) spatial diagnostic sampler for packed YUV422 frames
/// (`UYVY` or `YUYV`, e.g. `720x480` weave or deinterlaced fallback capture).
pub fn compute_detail_metrics_yuv422(
    frame: &[u8],
    width: usize,
    height: usize,
    bpl: usize,
    is_yuyv: bool,
) -> Option<DetailMetrics> {
    let min_bytes = bpl.checked_mul(height)?;
    if width < 64 || height < 24 || bpl < width.checked_mul(2)? || frame.len() < min_bytes {
        return None;
    }
    let y_off = usize::from(!is_yuyv);
    let x_step = (width - 16).div_ceil(25).max(2);
    sample_sparse_grid(width, height, bpl, x_step, |off| {
        i32::from(frame[off + y_off])
    })
}
