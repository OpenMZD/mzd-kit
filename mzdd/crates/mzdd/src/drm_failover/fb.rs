// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-dependency XRGB8888 software blitter & 5x7 crash-loop recovery banner renderer.

use mzd_protocol::{
    CAM_PIXFMT_RGB565_PINGPONG, CAM_SHM_MAGIC, CAM_SHM_SIGNAL_WARMING, CAM_SHM_SLOT0_OFFSET,
};

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) const SCREEN_W: usize = 800;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) const SCREEN_H: usize = 480;

/// Compact 5x7 pixel bitmap glyph lookup (uppercase ASCII + digits + minimal punctuation,
/// ~240 bytes total — keeps stripped ARMv7 `mzdd` tiny with zero external font libraries).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const fn glyph_5x7(ch: u8) -> [u8; 7] {
    match ch {
        b'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        b'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        b'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        b'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        b'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        b'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        b'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        b'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        b'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        b'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        b'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        b'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        b'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        b'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        b'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        b'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        b'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        b'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        b'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        b'0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        b'1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        b'3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        b'4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        b'5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        b'6' => [0x0E, 0x10, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        b'7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        b'8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        b'9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x01, 0x0E],
        b'-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        b':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        b'(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        b')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        _ => [0x00; 7],
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn draw_text_5x7(
    dst: &mut [u32],
    stride_px: usize,
    x0: usize,
    y0: usize,
    scale: usize,
    color: u32,
    text: &str,
) {
    let mut cx = x0;
    for b in text.bytes() {
        let rows = glyph_5x7(b.to_ascii_uppercase());
        for (ry, &bits) in rows.iter().enumerate() {
            for rx in 0..5usize {
                if (bits & (1u8 << (4 - rx))) != 0 {
                    for sy in 0..scale {
                        let py = y0 + ry * scale + sy;
                        if py >= SCREEN_H {
                            continue;
                        }
                        let row_base = py * stride_px;
                        for sx in 0..scale {
                            let px = cx + rx * scale + sx;
                            if px < SCREEN_W {
                                dst[row_base + px] = color;
                            }
                        }
                    }
                }
            }
        }
        cx += 6 * scale;
    }
}

/// Render a minimal, zero-dependency crash-loop recovery banner onto an `800x480` XRGB8888
/// dumb buffer so bad Guest updates NEVER leave the driver staring at a silent black screen.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn render_crash_recovery_banner(dst: &mut [u32], stride_px: usize, crashes: u8) {
    if stride_px < SCREEN_W || dst.len() < stride_px * SCREEN_H {
        return;
    }
    const BG: u32 = 0x0010_141A;
    const TOP_BAR: u32 = 0x00B8_3228;
    const CARD: u32 = 0x001A_212B;
    const WHITE: u32 = 0x00F2_F5F8;
    const AMBER: u32 = 0x00F5_B942;
    const MUTED: u32 = 0x00A8_B4C4;

    for y in 0..SCREEN_H {
        let base = y * stride_px;
        let fill = if y < 68 { TOP_BAR } else { BG };
        dst[base..base + SCREEN_W].fill(fill);
        if (116..396).contains(&y) {
            dst[base + 48..base + SCREEN_W - 48].fill(CARD);
        }
    }

    draw_text_5x7(dst, stride_px, 48, 20, 4, WHITE, "MZD-KIT RECOVERY");
    let count_line = format!("GUEST CRASH LOOP ({crashes} FAILURES)");
    draw_text_5x7(dst, stride_px, 76, 150, 3, AMBER, &count_line);
    draw_text_5x7(
        dst,
        stride_px,
        76,
        220,
        2,
        WHITE,
        "REVERSE CAMERA SAFETY REMAINS ACTIVE",
    );
    draw_text_5x7(
        dst,
        stride_px,
        76,
        276,
        2,
        MUTED,
        "HOLD BACK AT BOOT FOR BOOTLOADER MENU",
    );
    draw_text_5x7(
        dst,
        stride_px,
        76,
        326,
        2,
        MUTED,
        "OR CHECK MZDCTL DIAG OVER USB",
    );
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[inline]
fn read_le_u32(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
}

/// Exact division-free RGB565 (LE `u16`) -> XRGB8888 (`0x00RRGGBB`) conversion via bit replication.
/// Matches `round(c * 255 / max)` for all 32 red/blue levels and all 64 green levels with zero
/// integer divisions on 32-bit ARMv7 Cortex-A9.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[inline]
pub(crate) fn rgb565_to_xrgb8888(p565: u16) -> u32 {
    let r5 = ((p565 >> 11) & 0x1f) as u32;
    let g6 = ((p565 >> 5) & 0x3f) as u32;
    let b5 = (p565 & 0x1f) as u32;
    let r = (r5 << 3) | (r5 >> 2);
    let g = (g6 << 2) | (g6 >> 4);
    let b = (b5 << 3) | (b5 >> 2);
    (r << 16) | (g << 8) | b
}

/// Validate a `cam_shm_rgb565.h` SHM buffer and blit its active ping-pong RGB565 slot into an
/// `800x480` XRGB8888 destination framebuffer (`stride_px >= 800`), returning `true` if a live
/// locked/unreported frame was blitted or `false` if the destination should be painted pure `#000000`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn blit_cam_shm_to_xrgb8888(shm: &[u8], dst: &mut [u32], stride_px: usize) -> bool {
    use std::sync::atomic::{fence, Ordering};

    if shm.len() < 64 || stride_px < SCREEN_W || dst.len() < stride_px * SCREEN_H {
        return false;
    }
    // Pair with `cam_shm_publish_slot_with_fps()` (`pixels -> __sync_synchronize() -> metadata ->
    // __sync_synchronize() -> frame_seq/active`): acquire after reading `active`/`frame_seq`, and
    // again after reading `active_slot`/metadata before loading slot pixels on weakly-ordered ARMv7.
    let active = read_le_u32(shm, 4);
    let frame_seq = read_le_u32(shm, 8);
    if active == 0 || frame_seq == 0 {
        return false;
    }
    fence(Ordering::Acquire);

    let magic = read_le_u32(shm, 0);
    let src_w = read_le_u32(shm, 12) as usize;
    let src_h = read_le_u32(shm, 16) as usize;
    let sig_state = read_le_u32(shm, 36);
    let active_slot = (read_le_u32(shm, 40) & 1) as usize;
    let pixfmt = read_le_u32(shm, 44);
    let slot_stride = read_le_u32(shm, 48) as usize;

    if magic != CAM_SHM_MAGIC
        || pixfmt != CAM_PIXFMT_RGB565_PINGPONG
        || sig_state == CAM_SHM_SIGNAL_WARMING
        || src_w == 0
        || src_h == 0
        || src_w > SCREEN_W
        || src_h > SCREEN_H
    {
        return false;
    }

    let Some(row_bytes) = src_w.checked_mul(2) else {
        return false;
    };
    let Some(frame_bytes) = row_bytes.checked_mul(src_h) else {
        return false;
    };
    if slot_stride < frame_bytes {
        return false;
    }
    let Some(slot_off) = active_slot.checked_mul(slot_stride) else {
        return false;
    };
    let Some(base) = CAM_SHM_SLOT0_OFFSET.checked_add(slot_off) else {
        return false;
    };
    let Some(end) = base.checked_add(frame_bytes) else {
        return false;
    };
    if end > shm.len() {
        return false;
    }
    fence(Ordering::Acquire);

    let src = &shm[base..end];
    let mut sy = 0usize;
    let mut y_rem = 0usize;
    for y in 0..SCREEN_H {
        let srow = &src[sy * row_bytes..(sy + 1) * row_bytes];
        let drow = &mut dst[y * stride_px..y * stride_px + SCREEN_W];
        let mut sx = 0usize;
        let mut x_rem = 0usize;
        for pixel in drow.iter_mut() {
            let p565 = u16::from_le_bytes([srow[sx * 2], srow[sx * 2 + 1]]);
            *pixel = rgb565_to_xrgb8888(p565);
            x_rem += src_w;
            if x_rem >= SCREEN_W {
                x_rem -= SCREEN_W;
                sx += 1;
            }
        }
        y_rem += src_h;
        if y_rem >= SCREEN_H {
            y_rem -= SCREEN_H;
            sy += 1;
        }
    }
    true
}
