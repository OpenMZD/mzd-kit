// SPDX-License-Identifier: GPL-3.0-or-later
//! Fail-closed payload decoder for Mazda Gen-1 UART5 RS-485 SDLP `0x01` RDS-TMC frames.

#[cfg(test)]
use super::{SdlpError, SDLP_MAX_PAYLOAD_LEN};
use super::{SdlpFrameRef, SDLP_MSG_RDS_TMC};
use mzdd_core::rds::RdsRawGroup;

/// Encode an SDLP `msg_id = 0x01` RDS-TMC payload (`5 B` sub-header + `group_count` + `N × 8 B`).
#[cfg(test)]
pub(crate) fn encode_rds_tmc_payload(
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

/// Typed dispatch over Mazda Gen-1 UART5 SDLP `msg_id`s consumed by Layer 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SdlpMessage<'a> {
    RdsTmc(SdlpRdsTmcMessage<'a>),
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
        other => Ok(SdlpMessage::Unknown {
            msg_id: other,
            payload: p,
        }),
    }
}
