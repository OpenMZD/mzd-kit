// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-allocation ITU-T H.264 §7.3.2.1.1 SPS RBSP parser and CODA960 compatibility policy.

/// Decoded subset of H.264 SPS fields governing CODA960 SEQ_INIT buffer compatibility.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct H264SpsSummary {
    pub profile_idc: u8,
    pub level_idc: u8,
    pub chroma_format_idc: u32,
    pub bit_depth_luma: u32,
    pub bit_depth_chroma: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    pub crop_left: u32,
    pub crop_right: u32,
    pub crop_top: u32,
    pub crop_bottom: u32,
    pub frame_mbs_only: bool,
    pub max_num_ref_frames: u32,
    pub effective_dpb_frames: u32,
}

/// Origin of the SPS currently programmed in CODA960 `SEQ_INIT`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ActiveSpsOrigin {
    #[default]
    None,
    /// Boot-time synthetic 800x480 pre-warm frame.
    Synthetic,
    /// Real stream SPS from an attached producer.
    Real,
}

struct H264BitReader<'a> {
    data: &'a [u8],
    bits_total: usize,
    bit_pos: usize,
}

impl<'a> H264BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            bits_total: data.len() * 8,
            bit_pos: 0,
        }
    }

    fn read_bits(&mut self, n: usize) -> Option<u32> {
        if n > 32 || self.bit_pos.checked_add(n)? > self.bits_total {
            return None;
        }
        let mut val = 0u32;
        for i in 0..n {
            let idx = self.bit_pos + i;
            let bit = u32::from((self.data[idx >> 3] >> (7 - (idx & 7))) & 1);
            val = (val << 1) | bit;
        }
        self.bit_pos += n;
        Some(val)
    }

    fn skip_bits(&mut self, n: usize) -> bool {
        let Some(next) = self.bit_pos.checked_add(n) else {
            return false;
        };
        if next > self.bits_total {
            return false;
        }
        self.bit_pos = next;
        true
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut zeros = 0usize;
        loop {
            let bit = self.read_bits(1)?;
            if bit == 1 {
                break;
            }
            zeros += 1;
            if zeros > 24 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(zeros)?;
        Some(((1u32 << zeros) - 1) + suffix)
    }

    fn read_se(&mut self) -> Option<i32> {
        let u = self.read_ue()?;
        if (u & 1) != 0 {
            Some(((u + 1) >> 1) as i32)
        } else {
            Some(-((u >> 1) as i32))
        }
    }

    fn skip_scaling_list(&mut self, size: usize) -> bool {
        let mut last_scale = 8i32;
        let mut next_scale = 8i32;
        for _ in 0..size {
            if next_scale != 0 {
                let Some(delta) = self.read_se() else {
                    return false;
                };
                next_scale = (last_scale + delta + 256).rem_euclid(256);
            }
            if next_scale != 0 {
                last_scale = next_scale;
            }
        }
        true
    }

    fn skip_hrd_params(&mut self) -> bool {
        let Some(cpb_cnt_minus1) = self.read_ue() else {
            return false;
        };
        if cpb_cnt_minus1 > 31 || !self.skip_bits(8) {
            return false;
        }
        for _ in 0..=cpb_cnt_minus1 {
            if self.read_ue().is_none() || self.read_ue().is_none() || !self.skip_bits(1) {
                return false;
            }
        }
        self.skip_bits(20)
    }
}

fn is_high_profile_idc(p: u8) -> bool {
    matches!(
        p,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    )
}

fn is_supported_coda_profile(p: u8) -> bool {
    matches!(p, 66 | 77 | 88 | 100)
}

fn strip_epb_to_stack(nal: &[u8], rbsp: &mut [u8; 256]) -> Option<usize> {
    let mut rbsp_len = 0usize;
    let mut i = 1usize;
    while i < nal.len() {
        if i + 2 < nal.len() && nal[i] == 0x00 && nal[i + 1] == 0x00 && nal[i + 2] == 0x03 {
            if rbsp_len + 2 > rbsp.len() {
                return None;
            }
            rbsp[rbsp_len] = 0x00;
            rbsp[rbsp_len + 1] = 0x00;
            rbsp_len += 2;
            i += 3;
        } else {
            if rbsp_len + 1 > rbsp.len() {
                return None;
            }
            rbsp[rbsp_len] = nal[i];
            rbsp_len += 1;
            i += 1;
        }
    }
    (rbsp_len >= 3).then_some(rbsp_len)
}

fn parse_high_profile_fields(br: &mut H264BitReader<'_>, out: &mut H264SpsSummary) -> bool {
    let Some(chroma) = br.read_ue() else {
        return false;
    };
    if chroma > 3 {
        return false;
    }
    out.chroma_format_idc = chroma;
    if chroma == 3 && !br.skip_bits(1) {
        return false;
    }
    let (Some(bd_luma), Some(bd_chroma)) = (br.read_ue(), br.read_ue()) else {
        return false;
    };
    if bd_luma > 6 || bd_chroma > 6 {
        return false;
    }
    out.bit_depth_luma = bd_luma + 8;
    out.bit_depth_chroma = bd_chroma + 8;
    if br.read_bits(1).is_none() {
        return false;
    }
    let Some(scaling_present) = br.read_bits(1) else {
        return false;
    };
    if scaling_present != 0 {
        let count = if chroma != 3 { 8usize } else { 12usize };
        for k in 0..count {
            let Some(list_present) = br.read_bits(1) else {
                return false;
            };
            if list_present != 0 && !br.skip_scaling_list(if k < 6 { 16 } else { 64 }) {
                return false;
            }
        }
    }
    true
}

fn skip_poc_fields(br: &mut H264BitReader<'_>) -> bool {
    let Some(log2_max_fn_m4) = br.read_ue() else {
        return false;
    };
    if log2_max_fn_m4 > 12 {
        return false;
    }
    let Some(poc_type) = br.read_ue() else {
        return false;
    };
    if poc_type > 2 {
        return false;
    }
    if poc_type == 0 {
        return br.read_ue().is_some_and(|v| v <= 12);
    }
    if poc_type == 1 {
        if !br.skip_bits(1) || br.read_se().is_none() || br.read_se().is_none() {
            return false;
        }
        let Some(cycle) = br.read_ue() else {
            return false;
        };
        if cycle > 255 {
            return false;
        }
        for _ in 0..cycle {
            if br.read_se().is_none() {
                return false;
            }
        }
    }
    true
}

fn parse_vui_dpb_override(br: &mut H264BitReader<'_>, out: &mut H264SpsSummary) -> bool {
    let Some(ar_present) = br.read_bits(1) else {
        return false;
    };
    if ar_present != 0 {
        let Some(ar_idc) = br.read_bits(8) else {
            return false;
        };
        if ar_idc == 255 && !br.skip_bits(32) {
            return false;
        }
    }
    let Some(overscan) = br.read_bits(1) else {
        return false;
    };
    if overscan != 0 && !br.skip_bits(1) {
        return false;
    }
    let Some(sig_type) = br.read_bits(1) else {
        return false;
    };
    if sig_type != 0 {
        if !br.skip_bits(4) {
            return false;
        }
        let Some(colour_desc) = br.read_bits(1) else {
            return false;
        };
        if colour_desc != 0 && !br.skip_bits(24) {
            return false;
        }
    }
    let Some(chroma_loc) = br.read_bits(1) else {
        return false;
    };
    if chroma_loc != 0 && (br.read_ue().is_none() || br.read_ue().is_none()) {
        return false;
    }
    let Some(timing) = br.read_bits(1) else {
        return false;
    };
    if timing != 0 && !br.skip_bits(65) {
        return false;
    }
    let Some(nal_hrd) = br.read_bits(1) else {
        return false;
    };
    if nal_hrd != 0 && !br.skip_hrd_params() {
        return false;
    }
    let Some(vcl_hrd) = br.read_bits(1) else {
        return false;
    };
    if vcl_hrd != 0 && !br.skip_hrd_params() {
        return false;
    }
    if (nal_hrd != 0 || vcl_hrd != 0) && !br.skip_bits(1) {
        return false;
    }
    if !br.skip_bits(1) {
        return false;
    }
    let Some(bsr) = br.read_bits(1) else {
        return false;
    };
    if bsr != 0 {
        if !br.skip_bits(1)
            || br.read_ue().is_none()
            || br.read_ue().is_none()
            || br.read_ue().is_none()
            || br.read_ue().is_none()
            || br.read_ue().is_none()
        {
            return false;
        }
        let Some(max_dec_fb) = br.read_ue() else {
            return false;
        };
        if max_dec_fb > out.effective_dpb_frames {
            out.effective_dpb_frames = max_dec_fb;
        }
    }
    true
}

/// Pure, zero-allocation ITU-T H.264 §7.3.2.1.1 SPS RBSP parser.
///
/// Accepts raw SPS NAL payload starting at the NAL header byte (`0x27` / `0x67`, type == 7).
/// Fails closed (`None`) on any truncation, overflow, or invalid syntax.
pub fn parse_h264_sps(nal: &[u8]) -> Option<H264SpsSummary> {
    if nal.len() < 4 || nal.len() > 256 || (nal[0] & 0x1F) != 7 {
        return None;
    }
    let mut rbsp = [0u8; 256];
    let rbsp_len = strip_epb_to_stack(nal, &mut rbsp)?;
    let mut br = H264BitReader::new(&rbsp[..rbsp_len]);

    let profile_idc = br.read_bits(8)? as u8;
    let _constraints = br.read_bits(8)?;
    let level_idc = br.read_bits(8)? as u8;
    let _sps_id = br.read_ue()?;

    let mut out = H264SpsSummary {
        profile_idc,
        level_idc,
        chroma_format_idc: 1,
        bit_depth_luma: 8,
        bit_depth_chroma: 8,
        ..H264SpsSummary::default()
    };

    if is_high_profile_idc(profile_idc) && !parse_high_profile_fields(&mut br, &mut out) {
        return None;
    }
    if !skip_poc_fields(&mut br) {
        return None;
    }

    let max_ref = br.read_ue()?;
    if max_ref > 16 {
        return None;
    }
    let _gaps = br.read_bits(1)?;
    let w_mbs_m1 = br.read_ue()?;
    let h_map_m1 = br.read_ue()?;
    if w_mbs_m1 > 511 || h_map_m1 > 511 {
        return None;
    }
    let frame_mbs_only = br.read_bits(1)?;
    if frame_mbs_only == 0 && !br.skip_bits(1) {
        return None;
    }
    if !br.skip_bits(1) {
        return None;
    }

    out.max_num_ref_frames = max_ref;
    out.effective_dpb_frames = max_ref;
    out.frame_mbs_only = frame_mbs_only != 0;
    out.coded_width = (w_mbs_m1 + 1) * 16;
    out.coded_height = (2 - frame_mbs_only) * (h_map_m1 + 1) * 16;

    if br.read_bits(1)? != 0 {
        out.crop_left = br.read_ue()?;
        out.crop_right = br.read_ue()?;
        out.crop_top = br.read_ue()?;
        out.crop_bottom = br.read_ue()?;
    }

    if br.read_bits(1)? != 0 && !parse_vui_dpb_override(&mut br, &mut out) {
        return None;
    }

    (out.coded_width > 0 && out.coded_height > 0).then_some(out)
}

/// Check whether an incoming real H.264 SPS is CODA960 `SEQ_INIT` buffer-compatible with the
/// currently active (synthetic pre-warm) SPS.
pub fn sps_is_coda_compatible(incoming_sps: &[u8], active_sps: &[u8]) -> bool {
    if incoming_sps.is_empty() || active_sps.is_empty() {
        return false;
    }
    if incoming_sps == active_sps {
        return true;
    }
    let (Some(inc), Some(act)) = (parse_h264_sps(incoming_sps), parse_h264_sps(active_sps)) else {
        return false;
    };
    inc.coded_width == act.coded_width
        && inc.coded_height == act.coded_height
        && inc.crop_left == act.crop_left
        && inc.crop_right == act.crop_right
        && inc.crop_top == act.crop_top
        && inc.crop_bottom == act.crop_bottom
        && inc.chroma_format_idc == 1
        && act.chroma_format_idc == 1
        && inc.bit_depth_luma == 8
        && inc.bit_depth_chroma == 8
        && act.bit_depth_luma == 8
        && act.bit_depth_chroma == 8
        && inc.frame_mbs_only
        && act.frame_mbs_only
        && is_supported_coda_profile(inc.profile_idc)
        && is_supported_coda_profile(act.profile_idc)
        && inc.profile_idc <= act.profile_idc
        && inc.effective_dpb_frames <= act.effective_dpb_frames
}

/// Decide whether CODA960 must perform a cold V4L2 teardown/re-init before submitting a VCL frame.
///
/// Rules:
/// 1. Never cold-reconfigure if OUTPUT streaming has not started yet.
/// 2. Always cold-reconfigure when `needs_reconfigure` is set (kernel `V4L2_EVENT_SOURCE_CHANGE`
///    or consecutive CODA960 `V4L2_BUF_FLAG_ERROR` decode failures).
/// 3. When replacing the synthetic boot pre-warm SPS (`ActiveSpsOrigin::Synthetic`), stay on the
///    warm `prewarmed=1` CODA960 fast path whenever `incoming_sps` is CODA960-compatible;
///    cold-reconfigure only on genuine incompatibility or parse failure.
/// 4. Once a real stream is live (`ActiveSpsOrigin::Real`), same-geometry in-band VUI updates pass
///    straight through without emitting `CMD_STOP`.
pub fn should_cold_reconfigure_vpu(
    out_streaming: bool,
    needs_reconfigure: bool,
    active_origin: ActiveSpsOrigin,
    incoming_sps: &[u8],
    active_sps: &[u8],
) -> bool {
    if !out_streaming {
        return false;
    }
    if needs_reconfigure {
        return true;
    }
    if active_origin == ActiveSpsOrigin::Synthetic
        && !incoming_sps.is_empty()
        && !active_sps.is_empty()
    {
        return !sps_is_coda_compatible(incoming_sps, active_sps);
    }
    false
}
