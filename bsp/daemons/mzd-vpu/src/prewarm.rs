// SPDX-License-Identifier: GPL-3.0-or-later
//! Embedded 800x480 High Profile Level 3.1 pre-warm H.264 IDR and zero-alloc Annex-B NAL scanner.

/// 800x480 H.264 High Profile (profile_idc=100, CABAC, 8x8dct) Level 3.1 Annex-B
/// SPS+PPS+IDR studio-black frame (Y=16, U=128, V=128), log2_max_frame_num=12,
/// poc_type=0, log2_max_poc_lsb=13, max_num_ref_frames=4, max_num_reorder_frames=0,
/// frame_cropping_flag=0 (exact 800x480).
///
/// Uses the exact 20-byte SPS (`0x27 0x64 0x00 0x1f ...`) and 4-byte PPS
/// (`0x28 0xee 0x3c 0xb0`) so CODA960 hits the zero-SEQ_INIT `prewarmed=1` fast path.
pub const PREWARM_800X480_H264: [u8; 146] = [
    0x00, 0x00, 0x00, 0x01, 0x27, 0x64, 0x00, 0x1f, 0xac, 0x13, 0x14, 0x50, 0x32, 0x0f, 0x69, 0xb8,
    0x08, 0x08, 0x30, 0x36, 0x82, 0x21, 0x19, 0x60, 0x00, 0x00, 0x00, 0x01, 0x28, 0xee, 0x3c, 0xb0,
    0x00, 0x00, 0x01, 0x65, 0x88, 0x80, 0x04, 0x00, 0x07, 0xff, 0xfe, 0xc0, 0x77, 0x81, 0x4b, 0x44,
    0x9b, 0x52, 0x5d, 0xc8, 0x55, 0xff, 0x7a, 0x0e, 0xa8, 0xaa, 0xd5, 0x86, 0xc5, 0x00, 0x00, 0x03,
    0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x05, 0x4d, 0x36, 0xb3, 0x9b, 0x89, 0x8e, 0x73, 0x96,
    0x00, 0x00, 0x03, 0x00, 0x03, 0x1a, 0x01, 0x13, 0x01, 0x92, 0x03, 0x00, 0x08, 0x88, 0x1a, 0xe0,
    0x65, 0x81, 0xd8, 0x06, 0xd8, 0x24, 0x80, 0xb9, 0x03, 0x18, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03,
    0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00,
    0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00,
    0x1a, 0x11,
];

/// H.264 Filler Data NAL size used to flush CODA960 DMA when kernel `disable_reorder=0`.
pub const FILLER_BYTES: usize = 518;

/// Construct the constant 518-byte H.264 Filler Data NAL (`00 00 00 01 0C [0xFF * 512] 80`).
pub const fn make_filler_nal() -> [u8; FILLER_BYTES] {
    let mut buf = [0xFFu8; FILLER_BYTES];
    buf[0] = 0x00;
    buf[1] = 0x00;
    buf[2] = 0x00;
    buf[3] = 0x01;
    buf[4] = 0x0C;
    buf[FILLER_BYTES - 1] = 0x80;
    buf
}

/// Locate the next Annex-B 3-byte (`00 00 01`) or 4-byte (`00 00 00 01`) start code at or after
/// `from`. Returns `(start_code_offset, nal_header_offset)`.
#[inline]
pub fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let len = data.len();
    let mut i = from;
    while i + 3 < len {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                return Some((i, i + 3));
            }
            if i + 4 < len && data[i + 2] == 0 && data[i + 3] == 1 {
                return Some((i, i + 4));
            }
        }
        i += 1;
    }
    None
}

/// Check whether an Annex-B bitstream contains any NAL unit of type `target` (`nal_byte & 0x1F`).
#[inline]
pub fn has_nal_type(data: &[u8], target: u8) -> bool {
    let mut pos = 0;
    while let Some((_, nal)) = find_start_code(data, pos) {
        if nal < data.len() && (data[nal] & 0x1F) == target {
            return true;
        }
        pos = nal;
    }
    false
}

/// Check whether an Annex-B bitstream contains a VCL slice NAL (non-IDR type 1 or IDR type 5).
#[inline]
pub fn has_vcl_slice(data: &[u8]) -> bool {
    let mut pos = 0;
    while let Some((_, nal)) = find_start_code(data, pos) {
        if nal < data.len() {
            let nt = data[nal] & 0x1F;
            if nt == 1 || nt == 5 {
                return true;
            }
        }
        pos = nal;
    }
    false
}

/// Extract the first NAL unit of type `target` as a zero-copy slice starting at the NAL header byte.
#[inline]
pub fn extract_nal_payload(data: &[u8], target: u8) -> Option<&[u8]> {
    let mut pos = 0;
    while let Some((_, nal)) = find_start_code(data, pos) {
        let next = find_start_code(data, nal);
        let nal_end = next.map_or(data.len(), |(sc, _)| sc);
        if nal < nal_end && (data[nal] & 0x1F) == target {
            return Some(&data[nal..nal_end]);
        }
        let Some((next_sc, _)) = next else {
            break;
        };
        pos = next_sc;
    }
    None
}

/// Format up to 32 bytes of an SPS payload as lowercase hex for diagnostic logs.
pub fn format_sps_hex(sps: &[u8]) -> String {
    let take = sps.len().min(32);
    let mut out = String::with_capacity(take * 2);
    for &b in &sps[..take] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}
