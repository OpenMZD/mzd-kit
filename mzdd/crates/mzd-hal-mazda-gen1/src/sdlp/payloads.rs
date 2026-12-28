// SPDX-License-Identifier: GPL-3.0-or-later
//! Typed payload encoders and fail-closed decoders for Mazda Gen-1 UART5 RS-485 SDLP frames
//! (`0x01` RDS-TMC, `0x02`/`0x03` HD Radio Main/Sub Tuner, `0x04` Japan VICS, `0x05` HD DSQM).

use super::{
    SdlpError, SdlpFrameRef, SDLP_MAX_PAYLOAD_LEN, SDLP_MSG_HD_DSQM, SDLP_MSG_HD_MAIN_TUNER,
    SDLP_MSG_HD_SUB_TUNER, SDLP_MSG_JAPAN_VICS, SDLP_MSG_RDS_TMC,
};
use mzdd_core::rds::RdsRawGroup;

/// Encode an SDLP `msg_id = 0x01` RDS-TMC payload (`5 B` sub-header + `group_count` + `N × 8 B`).
pub fn encode_rds_tmc_payload(
    header: [u8; 5],
    groups: &[RdsRawGroup],
) -> Result<Vec<u8>, SdlpError> {
    let payload_len = 6 + groups.len().saturating_mul(8);
    if groups.len() > usize::from(u8::MAX) || payload_len > SDLP_MAX_PAYLOAD_LEN {
        return Err(SdlpError::PayloadTooLarge(payload_len));
    }
    let mut out = Vec::with_capacity(payload_len);
    out.extend_from_slice(&header);
    out.push(groups.len() as u8);
    for g in groups {
        out.extend_from_slice(&g.block_a.to_be_bytes());
        out.extend_from_slice(&g.block_b.to_be_bytes());
        out.extend_from_slice(&g.block_c.to_be_bytes());
        out.extend_from_slice(&g.block_d.to_be_bytes());
    }
    Ok(out)
}

/// Payload-level structural errors (all checked fail-closed after CRC-16 verification).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SdlpPayloadError {
    /// Payload was shorter than the minimum fixed sub-header for its `msg_id`.
    Truncated {
        msg_id: u8,
        needed: usize,
        actual: usize,
    },
    /// Declared sub-field length/count did not match the surrounding SDLP payload bounds.
    LengthMismatch {
        msg_id: u8,
        expected: usize,
        actual: usize,
    },
}

/// Decoded SDLP `msg_id = 0x01` RDS-TMC payload containing `0..=N` standard 4-block RDS groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SdlpRdsTmcMessage<'a> {
    /// 5-byte TAU sub-header preceding `group_count` (preserved verbatim for diagnostics).
    pub header: [u8; 5],
    /// Declared 4-block group count (`payload[5]`).
    pub group_count: u8,
    groups_raw: &'a [u8],
}

impl<'a> SdlpRdsTmcMessage<'a> {
    /// Zero-allocation iterator over every 4-block (`[Block A, B, C, D]`, BE16) RDS/RBDS group.
    pub fn groups(&self) -> impl Iterator<Item = RdsRawGroup> + 'a {
        self.groups_raw.chunks_exact(8).map(|chunk| RdsRawGroup {
            block_a: u16::from_be_bytes([chunk[0], chunk[1]]),
            block_b: u16::from_be_bytes([chunk[2], chunk[3]]),
            block_c: u16::from_be_bytes([chunk[4], chunk[5]]),
            block_d: u16::from_be_bytes([chunk[6], chunk[7]]),
        })
    }
}

/// Identifies which HD Radio tuner originated an SDLP `0x02`/`0x03` frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdTunerId {
    /// Main tuner (`msg_id = 0x02`).
    Main,
    /// Background sub-tuner (`msg_id = 0x03`).
    Sub,
}

/// HD Radio SDLP sub-message dispatch kind (`payload[0]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdSubKind {
    LotBody,
    LotHeader,
    AasData,
    ServiceInfo,
    BasicSis,
    TuneGetStatus,
    DummyOrReserved(u8),
}

impl HdSubKind {
    pub const fn from_u8(id: u8) -> Self {
        match id {
            2 => Self::LotBody,
            3 => Self::LotHeader,
            4 => Self::AasData,
            6 => Self::ServiceInfo,
            8 => Self::BasicSis,
            9 => Self::TuneGetStatus,
            other => Self::DummyOrReserved(other),
        }
    }
}

/// Single bounds-checked parameter TLV inside an HD Radio `BasicSIS` (`hd_msg_id == 8`) stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HdBasicSisTlv<'a> {
    pub param_type: u8,
    pub status: u8,
    pub value: &'a [u8],
}

/// Parsed HD Radio `BasicSIS` (`hd_msg_id == 8`) TLV container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HdBasicSis<'a> {
    pub param_count: u8,
    /// 32-bit big-endian HD Radio Station ID (`param_type == 0`, `value.len() >= 4`), when present.
    pub station_id: Option<u32>,
    tlvs_raw: &'a [u8],
}

impl<'a> HdBasicSis<'a> {
    /// Iterate over all validated `[param_type:u8, status:u8, len:u8, val:len B]` TLVs.
    pub fn tlvs(&self) -> HdBasicSisTlvIter<'a> {
        HdBasicSisTlvIter {
            remaining: self.tlvs_raw,
            left: self.param_count,
        }
    }
}

/// Zero-allocation iterator over [`HdBasicSisTlv`] entries.
#[derive(Debug, Clone)]
pub struct HdBasicSisTlvIter<'a> {
    remaining: &'a [u8],
    left: u8,
}

impl<'a> Iterator for HdBasicSisTlvIter<'a> {
    type Item = HdBasicSisTlv<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.left == 0 || self.remaining.len() < 3 {
            return None;
        }
        let param_type = self.remaining[0];
        let status = self.remaining[1];
        let vlen = usize::from(self.remaining[2]);
        let end = 3usize.checked_add(vlen)?;
        if end > self.remaining.len() {
            self.left = 0;
            return None;
        }
        let value = &self.remaining[3..end];
        self.remaining = &self.remaining[end..];
        self.left -= 1;
        Some(HdBasicSisTlv {
            param_type,
            status,
            value,
        })
    }
}

/// Parsed HD Radio `TuneGetStatus` (`hd_msg_id == 9`) status snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HdTuneStatus {
    pub mode: u8,
    pub sub_status: Option<u8>,
}

/// Decoded SDLP `msg_id = 0x02` / `0x03` HD Radio message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SdlpHdMessage<'a> {
    pub tuner: HdTunerId,
    pub hd_msg_id: u8,
    pub sub_kind: HdSubKind,
    pub reserved: u8,
    pub param_a: u8,
    pub param_b: u8,
    pub data_len: u16,
    pub data: &'a [u8],
}

impl<'a> SdlpHdMessage<'a> {
    /// Parse `BasicSIS` (`hd_msg_id == 8`) TLV list (`param_count = data[9]`, TLVs at `data[10..]`).
    ///
    /// Fails closed (`None`) if any TLV length exceeds `data` bounds.
    pub fn parse_basic_sis(&self) -> Option<HdBasicSis<'a>> {
        if self.sub_kind != HdSubKind::BasicSis || self.data.len() < 10 {
            return None;
        }
        let param_count = self.data[9];
        let tlvs_raw = &self.data[10..];

        let mut cursor = tlvs_raw;
        let mut station_id = None;
        for _ in 0..param_count {
            if cursor.len() < 3 {
                return None;
            }
            let ptype = cursor[0];
            let vlen = usize::from(cursor[2]);
            let end = 3usize.checked_add(vlen)?;
            if end > cursor.len() {
                return None;
            }
            let val = &cursor[3..end];
            if ptype == 0 && station_id.is_none() && val.len() >= 4 {
                station_id = Some(u32::from_be_bytes([val[0], val[1], val[2], val[3]]));
            }
            cursor = &cursor[end..];
        }

        Some(HdBasicSis {
            param_count,
            station_id,
            tlvs_raw,
        })
    }

    /// Parse `TuneGetStatus` (`hd_msg_id == 9`): mode `0` reads `data[19]`, mode `2` reads `data[6]`.
    pub fn parse_tune_get_status(&self) -> Option<HdTuneStatus> {
        if self.sub_kind != HdSubKind::TuneGetStatus || self.data.len() < 2 {
            return None;
        }
        let mode = self.data[1];
        let sub_status = match mode {
            0 => self.data.get(19).copied(),
            2 => self.data.get(6).copied(),
            _ => None,
        };
        Some(HdTuneStatus { mode, sub_status })
    }
}

/// Decoded SDLP `msg_id = 0x04` Japan FM VICS payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SdlpVicsMessage<'a> {
    pub header_b0: u8,
    pub header_b1: u8,
    pub declared_len: u16,
    pub body: &'a [u8],
}

/// Decoded SDLP `msg_id = 0x05` HD Radio DSQM telemetry message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SdlpDsqmMessage {
    pub status: u8,
    pub channel: u8,
    pub flag_msb: bool,
    pub dsqm: u16,
}

/// Typed dispatch over all known Mazda Gen-1 UART5 SDLP `msg_id`s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SdlpMessage<'a> {
    RdsTmc(SdlpRdsTmcMessage<'a>),
    HdRadio(SdlpHdMessage<'a>),
    JapanVics(SdlpVicsMessage<'a>),
    HdDsqm(SdlpDsqmMessage),
    Unknown { msg_id: u8, payload: &'a [u8] },
}

/// Decode a CRC-verified [`SdlpFrameRef`] into its typed [`SdlpMessage`], validating every length
/// and offset fail-closed.
pub fn decode_sdlp_payload(frame: SdlpFrameRef<'_>) -> Result<SdlpMessage<'_>, SdlpPayloadError> {
    let p = frame.payload;
    match frame.msg_id {
        SDLP_MSG_RDS_TMC => {
            if p.len() < 6 {
                return Err(SdlpPayloadError::Truncated {
                    msg_id: frame.msg_id,
                    needed: 6,
                    actual: p.len(),
                });
            }
            let group_count = p[5];
            let expected = 6usize + usize::from(group_count) * 8;
            if p.len() != expected {
                return Err(SdlpPayloadError::LengthMismatch {
                    msg_id: frame.msg_id,
                    expected,
                    actual: p.len(),
                });
            }
            Ok(SdlpMessage::RdsTmc(SdlpRdsTmcMessage {
                header: [p[0], p[1], p[2], p[3], p[4]],
                group_count,
                groups_raw: &p[6..],
            }))
        }
        SDLP_MSG_HD_MAIN_TUNER | SDLP_MSG_HD_SUB_TUNER => {
            if p.len() < 6 {
                return Err(SdlpPayloadError::Truncated {
                    msg_id: frame.msg_id,
                    needed: 6,
                    actual: p.len(),
                });
            }
            let data_len = u16::from_be_bytes([p[4], p[5]]);
            let end = 6usize + usize::from(data_len);
            if end > p.len() {
                return Err(SdlpPayloadError::LengthMismatch {
                    msg_id: frame.msg_id,
                    expected: end,
                    actual: p.len(),
                });
            }
            let hd_msg_id = p[0];
            Ok(SdlpMessage::HdRadio(SdlpHdMessage {
                tuner: if frame.msg_id == SDLP_MSG_HD_MAIN_TUNER {
                    HdTunerId::Main
                } else {
                    HdTunerId::Sub
                },
                hd_msg_id,
                sub_kind: HdSubKind::from_u8(hd_msg_id),
                reserved: p[1],
                param_a: p[2],
                param_b: p[3],
                data_len,
                data: &p[6..end],
            }))
        }
        SDLP_MSG_JAPAN_VICS => {
            if p.len() < 4 {
                return Err(SdlpPayloadError::Truncated {
                    msg_id: frame.msg_id,
                    needed: 4,
                    actual: p.len(),
                });
            }
            let declared_len = u16::from_be_bytes([p[2], p[3]]);
            Ok(SdlpMessage::JapanVics(SdlpVicsMessage {
                header_b0: p[0],
                header_b1: p[1],
                declared_len,
                body: &p[4..],
            }))
        }
        SDLP_MSG_HD_DSQM => {
            if p.len() < 4 {
                return Err(SdlpPayloadError::Truncated {
                    msg_id: frame.msg_id,
                    needed: 4,
                    actual: p.len(),
                });
            }
            Ok(SdlpMessage::HdDsqm(SdlpDsqmMessage {
                status: p[0],
                channel: p[1] & 0x7F,
                flag_msb: (p[1] & 0x80) != 0,
                dsqm: u16::from_be_bytes([p[2], p[3]]),
            }))
        }
        other => Ok(SdlpMessage::Unknown {
            msg_id: other,
            payload: p,
        }),
    }
}
