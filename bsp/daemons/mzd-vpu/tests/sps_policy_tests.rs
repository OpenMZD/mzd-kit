// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for CODA960 SPS policy, H.264 Annex-B scanner, and NV12/YU12 pixel helpers.

use mzd_protocol::dmabuf::PRESENT_FLAG_RIGHT_EDGE_LUMA;
use mzd_vpu::pixel::{nv12_to_bgra, sample_nv12_right_edge_luma, yuv420_to_bgra};
use mzd_vpu::prewarm::{
    FILLER_BYTES, PREWARM_800X480_H264, extract_nal_payload, find_start_code, format_sps_hex,
    has_nal_type, has_vcl_slice, make_filler_nal,
};
use mzd_vpu::sps_policy::{
    ActiveSpsOrigin, parse_h264_sps, should_cold_reconfigure_vpu, sps_is_coda_compatible,
};
use mzd_vpu::{DST_H, DST_W};

const HIGH_800X480_SPS_A: &[u8] = &[
    0x67, 0x64, 0x00, 0x20, 0xac, 0x13, 0x14, 0x50, 0x32, 0x0f, 0x69, 0xa8, 0x08, 0x08, 0x08, 0x3c,
    0x58, 0xb9, 0x60,
];

#[test]
fn sps_parser_decodes_prewarm_high_profile() {
    let prewarm_sps = &PREWARM_800X480_H264[4..24];
    let parsed = parse_h264_sps(prewarm_sps).expect("prewarm SPS must parse");
    assert_eq!(parsed.profile_idc, 100);
    assert_eq!((parsed.coded_width, parsed.coded_height), (800, 480));
    assert_eq!(
        (
            parsed.crop_left,
            parsed.crop_right,
            parsed.crop_top,
            parsed.crop_bottom
        ),
        (0, 0, 0, 0)
    );
    assert_eq!(parsed.chroma_format_idc, 1);
    assert_eq!((parsed.bit_depth_luma, parsed.bit_depth_chroma), (8, 8));
    assert!(parsed.frame_mbs_only);
    assert_eq!(parsed.max_num_ref_frames, 4);
    assert_eq!(parsed.effective_dpb_frames, 4);
}

#[test]
fn sps_policy_drive3_prewarm_compatibility_and_rejections() {
    let prewarm_sps = &PREWARM_800X480_H264[4..24];

    // Drive #3 exact case: 20-byte 800x480 High Profile SPS differing in
    // nal_ref_idc (0x67 vs 0x27), level_idc (3.2 vs 3.1), and VUI full_range/color bytes.
    let mut high_800x480_lvl32_sps = prewarm_sps.to_vec();
    high_800x480_lvl32_sps[0] = 0x67;
    high_800x480_lvl32_sps[3] = 0x20;
    high_800x480_lvl32_sps[11] ^= 0x10;
    high_800x480_lvl32_sps[14] = 0x08;

    let baseline_800x480: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0x95, 0xb0, 0x32, 0x0f, 0x64];
    let high_1280x720: &[u8] = &[
        0x67, 0x64, 0x00, 0x1f, 0xac, 0x13, 0x14, 0x50, 0x14, 0x01, 0x6e, 0x9b, 0x80, 0x80, 0x83,
        0x03, 0xc5, 0x8b, 0x96,
    ];
    let high_800x480_ref6: &[u8] = &[
        0x67, 0x64, 0x00, 0x1f, 0xac, 0x13, 0x14, 0x70, 0x32, 0x0f, 0x69, 0xb8, 0x08, 0x08, 0x30,
        0x3c, 0x58, 0xb9, 0xe0,
    ];
    let high_800x472_cropped: &[u8] = &[
        0x67, 0x64, 0x00, 0x1f, 0xac, 0x13, 0x14, 0x50, 0x32, 0x0f, 0x7e, 0x59, 0xb8, 0x08, 0x08,
        0x30, 0x3c, 0x58, 0xb9, 0x60,
    ];
    let high_800x480_interlaced: &[u8] = &[
        0x67, 0x64, 0x00, 0x1f, 0xac, 0x13, 0x14, 0x50, 0x32, 0x1e, 0x48,
    ];
    let corrupt_sps: &[u8] = &[0x67, 0x64, 0x00];

    // Not streaming -> never cold-reconfigure.
    assert!(!should_cold_reconfigure_vpu(
        false,
        true,
        ActiveSpsOrigin::Synthetic,
        &high_800x480_lvl32_sps,
        prewarm_sps
    ));
    assert!(!should_cold_reconfigure_vpu(
        false,
        false,
        ActiveSpsOrigin::Synthetic,
        high_1280x720,
        prewarm_sps
    ));

    // Compatible 800x480 SPSs (and exact match / empty) stay on warm prewarmed=1 fast path.
    for compat in [
        &high_800x480_lvl32_sps[..],
        HIGH_800X480_SPS_A,
        baseline_800x480,
    ] {
        assert!(sps_is_coda_compatible(compat, prewarm_sps));
        assert!(!should_cold_reconfigure_vpu(
            true,
            false,
            ActiveSpsOrigin::Synthetic,
            compat,
            prewarm_sps
        ));
    }
    assert!(!should_cold_reconfigure_vpu(
        true,
        false,
        ActiveSpsOrigin::Synthetic,
        prewarm_sps,
        prewarm_sps
    ));
    assert!(!should_cold_reconfigure_vpu(
        true,
        false,
        ActiveSpsOrigin::Synthetic,
        &[],
        prewarm_sps
    ));

    // Genuine incompatibility or malformed SPS replacing synthetic pre-warm -> MUST cold-reconfigure.
    for bad in [
        high_1280x720,
        high_800x480_ref6,
        high_800x472_cropped,
        high_800x480_interlaced,
        corrupt_sps,
    ] {
        assert!(!sps_is_coda_compatible(bad, prewarm_sps));
        assert!(should_cold_reconfigure_vpu(
            true,
            false,
            ActiveSpsOrigin::Synthetic,
            bad,
            prewarm_sps
        ));
    }
}

#[test]
fn sps_policy_issue22_live_stream_and_source_change() {
    let mut high_800x480_vui_flip = HIGH_800X480_SPS_A.to_vec();
    high_800x480_vui_flip[11] ^= 0x10;

    // Issue #22: live real stream VUI flip passes through without cold-reconfigure.
    for live in [&high_800x480_vui_flip[..], HIGH_800X480_SPS_A, &[]] {
        assert!(!should_cold_reconfigure_vpu(
            true,
            false,
            ActiveSpsOrigin::Real,
            live,
            HIGH_800X480_SPS_A
        ));
    }

    // Explicit V4L2_EVENT_SOURCE_CHANGE or decode-error streak ALWAYS cold-reconfigures.
    for ev in [&high_800x480_vui_flip[..], HIGH_800X480_SPS_A, &[]] {
        assert!(should_cold_reconfigure_vpu(
            true,
            true,
            ActiveSpsOrigin::Real,
            ev,
            HIGH_800X480_SPS_A
        ));
    }
}

#[test]
fn prewarm_bitstream_and_nal_scanner_work() {
    assert_eq!(find_start_code(&PREWARM_800X480_H264, 0), Some((0, 4)));
    assert!(has_nal_type(&PREWARM_800X480_H264, 7));
    assert!(has_nal_type(&PREWARM_800X480_H264, 8));
    assert!(has_nal_type(&PREWARM_800X480_H264, 5));
    assert!(has_vcl_slice(&PREWARM_800X480_H264));
    assert!(!has_vcl_slice(&PREWARM_800X480_H264[..32]));

    let sps = extract_nal_payload(&PREWARM_800X480_H264, 7).unwrap();
    assert_eq!(sps, &PREWARM_800X480_H264[4..24]);
    assert!(format_sps_hex(sps).starts_with("2764001f"));

    let filler = make_filler_nal();
    assert_eq!(filler.len(), FILLER_BYTES);
    assert_eq!(&filler[..5], &[0x00, 0x00, 0x00, 0x01, 0x0C]);
    assert!(filler[5..FILLER_BYTES - 1].iter().all(|&b| b == 0xFF));
    assert_eq!(filler[FILLER_BYTES - 1], 0x80);
}

#[test]
fn right_edge_luma_and_yuv_to_bgra_fallbacks_work() {
    let stride = DST_W;
    let y_plane = vec![160u8; stride * DST_H];
    let luma = sample_nv12_right_edge_luma(&y_plane, DST_W, DST_H, stride);
    assert_eq!(luma, PRESENT_FLAG_RIGHT_EDGE_LUMA | 160);
    assert_eq!(
        sample_nv12_right_edge_luma(&y_plane[..100], DST_W, DST_H, stride),
        0
    );
    assert_eq!(sample_nv12_right_edge_luma(&y_plane, 640, 480, 640), 0);

    let uv_nv12 = vec![128u8; stride * (DST_H / 2)];
    let mut dst = vec![0u8; DST_W * DST_H * 4];
    nv12_to_bgra(&y_plane, &uv_nv12, stride, stride, &mut dst);
    assert_eq!(&dst[..4], &[160, 160, 160, 255]);
    assert_eq!(&dst[dst.len() - 4..], &[160, 160, 160, 255]);

    let u_yu12 = vec![128u8; (stride / 2) * (DST_H / 2)];
    let v_yu12 = vec![128u8; (stride / 2) * (DST_H / 2)];
    let mut dst2 = vec![0u8; DST_W * DST_H * 4];
    yuv420_to_bgra(&y_plane, &u_yu12, &v_yu12, stride, stride / 2, &mut dst2);
    assert_eq!(dst, dst2);
}
