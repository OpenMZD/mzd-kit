// SPDX-License-Identifier: GPL-3.0-or-later
//! CPU pixel math for `mzd-cam`: BT.601 studio-range YUV422 -> RGB565 LUT converter and
//! `V4L2_CAM_DETAIL` 6-region spatial edge-energy diagnostics.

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

/// Spatial edge-energy and comb metrics emitted when `MZD_CAMERA_DIAGNOSTICS=1`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DetailMetrics {
    pub full_v: u32,
    pub full_h: u32,
    pub full_c: u32,
    pub top_v: u32,
    pub mid_v: u32,
    pub bot_v: u32,
    pub left_v: u32,
    pub right_v: u32,
}

#[inline(always)]
fn detail_luma_rgb565(px: u16) -> i32 {
    let r = i32::from((px >> 11) & 0x1F) * 255 / 31;
    let g = i32::from((px >> 5) & 0x3F) * 255 / 63;
    let b = i32::from(px & 0x1F) * 255 / 31;
    (77 * r + 150 * g + 29 * b) >> 8
}

#[inline(always)]
fn read_u16_le(frame: &[u8], row_off: usize, x: usize) -> u16 {
    let idx = row_off + x * 2;
    u16::from_le_bytes([frame[idx], frame[idx + 1]])
}

fn compute_detail_box(
    frame: &[u8],
    bpl: usize,
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
) -> (u32, u32, u32) {
    let (mut v_sum, mut h_sum, mut c_sum, mut n) = (0u64, 0u64, 0u64, 0u64);
    let mut y = y0;
    while y < y1 {
        let (prev_off, cur_off, next_off) = ((y - 1) * bpl, y * bpl, (y + 1) * bpl);
        let mut x = x0;
        while x < x1 {
            let l_prev = detail_luma_rgb565(read_u16_le(frame, prev_off, x));
            let l_cur = detail_luma_rgb565(read_u16_le(frame, cur_off, x));
            let l_next = detail_luma_rgb565(read_u16_le(frame, next_off, x));
            let l_right = detail_luma_rgb565(read_u16_le(frame, cur_off, x + 2));
            v_sum += (l_next - l_cur).unsigned_abs() as u64;
            h_sum += (l_right - l_cur).unsigned_abs() as u64;
            c_sum += (2 * l_cur - l_prev - l_next).unsigned_abs() as u64;
            n += 1;
            x += 4;
        }
        y += 2;
    }
    if n == 0 {
        return (0, 0, 0);
    }
    (
        ((v_sum * 100) / n) as u32,
        ((h_sum * 100) / n) as u32,
        ((c_sum * 100) / n) as u32,
    )
}

/// Compute the 6-region `V4L2_CAM_DETAIL` spatial metrics on a full `800x480` RGB565 frame.
pub fn compute_detail_metrics_rg16(frame: &[u8], bpl: usize) -> DetailMetrics {
    let (full_v, full_h, full_c) = compute_detail_box(frame, bpl, 80, 720, 48, 432);
    let (top_v, _, _) = compute_detail_box(frame, bpl, 120, 680, 48, 176);
    let (mid_v, _, _) = compute_detail_box(frame, bpl, 120, 680, 176, 304);
    let (bot_v, _, _) = compute_detail_box(frame, bpl, 120, 680, 304, 432);
    let (left_v, _, _) = compute_detail_box(frame, bpl, 60, 340, 80, 400);
    let (right_v, _, _) = compute_detail_box(frame, bpl, 460, 740, 80, 400);
    DetailMetrics {
        full_v,
        full_h,
        full_c,
        top_v,
        mid_v,
        bot_v,
        left_v,
        right_v,
    }
}
