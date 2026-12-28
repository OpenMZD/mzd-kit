// SPDX-License-Identifier: GPL-3.0-or-later
//! Clean-room Mazda Connect Gen-1 UART5 RS-485 **SDLP** (Serial Data Link Protocol) wire codec.
//!
//! Decodes the receive-only `500,000 bps` 8N1 RS-485 stream on `/dev/ttymxc4` (`&uart5`,
//! `DO_RS485_BUF_EN` `GPIO102` driven LOW) carrying TAU Tuner Data Services:
//! - `0x01`: RDS-TMC (`5 B` sub-header + `group_count: u8` + `N × 8 B` standard IEC 62106 4-block
//!   `[Block A, Block B, Block C, Block D]` big-endian groups)
//! - `0x02` / `0x03`: HD Radio Main / Sub Tuner (`LOT` header/body, `AAS`, `ServiceInfo`,
//!   `BasicSIS` TLV stream, `TuneGetStatus`)
//! - `0x04`: Japan FM VICS traffic payload
//! - `0x05`: HD Radio Digital Signal Quality Metric (`DSQM`)
//!
//! ## Wire Framing Summary (see `docs/UART5_SDLP_RDS.md`)
//! - **Delimiter:** `0x7E` (`SDLP_FRAME_SEP`), zero-length runs between consecutive `0x7E` are idle flags.
//! - **Literal non-XOR byte stuffing:** `0x7D 0x7D -> 0x7D`, `0x7D 0x7E -> 0x7E`.
//!   Unlike PPP/HDLC (RFC 1662), SDLP does **NOT** XOR escaped bytes with `0x20`; any byte other
//!   than `0x7D` or `0x7E` following `0x7D` taints and drops the current frame until the next `0x7E`.
//! - **Unescaped frame (`7..=1024 B`):**
//!   `[msg_id: u8][total_len: u16 BE][flags: u8][seq: u8][payload: 0..=1017 B][crc16: u16 BE]`
//!   where `total_len == 7 + payload.len()` and `crc16` is **CRC-16/KERMIT** (reflected polynomial
//!   `0x8408`, init `0x0000`, xorout `0x0000`) over bytes `0..total_len-2`, transmitted big-endian.
//!
//! Designed strictly `#![forbid(unsafe_code)]`, zero external crates, zero heap allocations in the
//! streaming RX hot path.

#![forbid(unsafe_code)]

mod payloads;
#[cfg(test)]
mod tests;

pub use payloads::{
    decode_sdlp_payload, encode_rds_tmc_payload, HdBasicSis, HdBasicSisTlv, HdBasicSisTlvIter,
    HdSubKind, HdTuneStatus, HdTunerId, SdlpDsqmMessage, SdlpHdMessage, SdlpMessage,
    SdlpPayloadError, SdlpRdsTmcMessage, SdlpVicsMessage,
};

/// UART5 RS-485 baud rate (`B500000`, 8N1, receive-only).
pub const SDLP_BAUD_RATE: u32 = 500_000;
/// Frame delimiter (`<SEP>`).
pub const SDLP_FRAME_SEP: u8 = 0x7E;
/// Literal escape prefix (`<ESC>`): only `7D 7D -> 7D` and `7D 7E -> 7E` are valid.
pub const SDLP_FRAME_ESC: u8 = 0x7D;
/// Unescaped header length: `[msg_id:u8, total_len:u16 BE, flags:u8, seq:u8]`.
pub const SDLP_HEADER_LEN: usize = 5;
/// Trailing CRC-16/KERMIT length (big-endian on wire).
pub const SDLP_CRC_LEN: usize = 2;
/// Minimum valid unescaped frame length (`5 B` header + `0 B` payload + `2 B` CRC).
pub const SDLP_MIN_FRAME_LEN: usize = SDLP_HEADER_LEN + SDLP_CRC_LEN;
/// Maximum valid unescaped frame length (`1024 B`).
pub const SDLP_MAX_FRAME_LEN: usize = 1024;
/// Maximum valid payload length (`1017 B`).
pub const SDLP_MAX_PAYLOAD_LEN: usize = SDLP_MAX_FRAME_LEN - SDLP_MIN_FRAME_LEN;

/// SDLP `msg_id` for RDS-TMC raw 4-block groups.
pub const SDLP_MSG_RDS_TMC: u8 = 0x01;
/// SDLP `msg_id` for HD Radio Main Tuner data services.
pub const SDLP_MSG_HD_MAIN_TUNER: u8 = 0x02;
/// SDLP `msg_id` for HD Radio Sub-Tuner data services.
pub const SDLP_MSG_HD_SUB_TUNER: u8 = 0x03;
/// SDLP `msg_id` for Japan FM VICS traffic data.
pub const SDLP_MSG_JAPAN_VICS: u8 = 0x04;
/// SDLP `msg_id` for HD Radio DSQM telemetry.
pub const SDLP_MSG_HD_DSQM: u8 = 0x05;

/// Compile-time CRC-16/KERMIT lookup table (reflected CCITT poly `0x8408`, init `0x0000`).
const CRC16_KERMIT_TABLE: [u16; 256] = {
    let mut table = [0u16; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = 0u16;
        let mut b = i as u16;
        let mut bit = 0u8;
        while bit < 8 {
            if ((crc ^ b) & 1) != 0 {
                crc = (crc >> 1) ^ 0x8408;
            } else {
                crc >>= 1;
            }
            b >>= 1;
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Compute CRC-16/KERMIT (reflected polynomial `0x8408`, init `0x0000`, xorout `0x0000`).
///
/// Check vector: `sdlp_crc16(b"123456789") == 0x2189`.
#[inline]
pub const fn sdlp_crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    let mut i = 0usize;
    while i < data.len() {
        let idx = ((crc ^ (data[i] as u16)) & 0x00FF) as usize;
        crc = (crc >> 8) ^ CRC16_KERMIT_TABLE[idx];
        i += 1;
    }
    crc
}

/// Link-layer framing / validation errors reported by [`SdlpDecoder`] or [`encode_sdlp_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SdlpError {
    /// Byte following `0x7D` was neither `0x7D` nor `0x7E` (frame tainted until next `0x7E`).
    InvalidEscape(u8),
    /// Unescaped frame exceeded [`SDLP_MAX_FRAME_LEN`] (`1024 B`).
    FrameOverflow,
    /// Unescaped frame was shorter than `7 B`, longer than `1024 B`, or header `total_len` did
    /// not match the actual unescaped frame length.
    InvalidLength {
        actual: usize,
        declared: Option<usize>,
    },
    /// Trailing big-endian CRC-16/KERMIT did not match the computed value.
    CrcMismatch { expected: u16, computed: u16 },
    /// Payload passed to encoder exceeded [`SDLP_MAX_PAYLOAD_LEN`] (`1017 B`).
    PayloadTooLarge(usize),
}

/// Diagnostic counters maintained by [`SdlpDecoder`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SdlpStats {
    pub frames_ok: u64,
    pub crc_errors: u64,
    pub length_errors: u64,
    pub escape_errors: u64,
    pub overflow_errors: u64,
}

/// Zero-copy view of one CRC-verified unescaped SDLP frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SdlpFrameRef<'a> {
    pub msg_id: u8,
    pub flags: u8,
    pub seq: u8,
    pub payload: &'a [u8],
}

impl<'a> SdlpFrameRef<'a> {
    pub fn to_owned(self) -> SdlpFrame {
        SdlpFrame {
            msg_id: self.msg_id,
            flags: self.flags,
            seq: self.seq,
            payload: self.payload.to_vec(),
        }
    }
}

/// Owned copy of one CRC-verified unescaped SDLP frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdlpFrame {
    pub msg_id: u8,
    pub flags: u8,
    pub seq: u8,
    pub payload: Vec<u8>,
}

impl SdlpFrame {
    pub fn as_ref(&self) -> SdlpFrameRef<'_> {
        SdlpFrameRef {
            msg_id: self.msg_id,
            flags: self.flags,
            seq: self.seq,
            payload: &self.payload,
        }
    }
}

/// Zero-allocation streaming RX state machine for Mazda SDLP over UART5 RS-485.
#[derive(Debug, Clone)]
pub struct SdlpDecoder {
    buf: [u8; SDLP_MAX_FRAME_LEN],
    len: usize,
    in_escape: bool,
    tainted: bool,
    stats: SdlpStats,
}

impl Default for SdlpDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl SdlpDecoder {
    pub const fn new() -> Self {
        Self {
            buf: [0u8; SDLP_MAX_FRAME_LEN],
            len: 0,
            in_escape: false,
            tainted: false,
            stats: SdlpStats {
                frames_ok: 0,
                crc_errors: 0,
                length_errors: 0,
                escape_errors: 0,
                overflow_errors: 0,
            },
        }
    }

    #[inline]
    pub const fn stats(&self) -> SdlpStats {
        self.stats
    }

    /// Reset in-flight framing state (preserves cumulative diagnostic counters).
    pub fn reset_frame(&mut self) {
        self.len = 0;
        self.in_escape = false;
        self.tainted = false;
    }

    fn append_unescaped(&mut self, byte: u8) -> Option<SdlpError> {
        if self.tainted {
            return None;
        }
        if self.len >= SDLP_MAX_FRAME_LEN {
            self.tainted = true;
            self.stats.overflow_errors += 1;
            return Some(SdlpError::FrameOverflow);
        }
        self.buf[self.len] = byte;
        self.len += 1;
        None
    }

    /// Feed a single wire byte into the streaming decoder with zero heap allocations.
    ///
    /// Invokes `on_event` whenever a complete frame passes validation or a link-layer error occurs.
    pub fn feed_byte_ref<F>(&mut self, byte: u8, mut on_event: F)
    where
        F: FnMut(Result<SdlpFrameRef<'_>, SdlpError>),
    {
        if self.in_escape {
            self.in_escape = false;
            if byte == SDLP_FRAME_ESC || byte == SDLP_FRAME_SEP {
                if let Some(err) = self.append_unescaped(byte) {
                    on_event(Err(err));
                }
            } else if !self.tainted {
                self.tainted = true;
                self.stats.escape_errors += 1;
                on_event(Err(SdlpError::InvalidEscape(byte)));
            }
            return;
        }

        match byte {
            SDLP_FRAME_ESC => {
                self.in_escape = true;
            }
            SDLP_FRAME_SEP => {
                let n = self.len;
                let was_tainted = self.tainted;
                self.len = 0;
                self.tainted = false;

                if was_tainted || n == 0 {
                    return;
                }
                if !(SDLP_MIN_FRAME_LEN..=SDLP_MAX_FRAME_LEN).contains(&n) {
                    self.stats.length_errors += 1;
                    on_event(Err(SdlpError::InvalidLength {
                        actual: n,
                        declared: None,
                    }));
                    return;
                }

                let wire_crc = u16::from_be_bytes([self.buf[n - 2], self.buf[n - 1]]);
                let calc_crc = sdlp_crc16(&self.buf[..n - 2]);
                if wire_crc != calc_crc {
                    self.stats.crc_errors += 1;
                    on_event(Err(SdlpError::CrcMismatch {
                        expected: wire_crc,
                        computed: calc_crc,
                    }));
                    return;
                }

                let declared = u16::from_be_bytes([self.buf[1], self.buf[2]]) as usize;
                if declared != n {
                    self.stats.length_errors += 1;
                    on_event(Err(SdlpError::InvalidLength {
                        actual: n,
                        declared: Some(declared),
                    }));
                    return;
                }

                self.stats.frames_ok += 1;
                let frame = SdlpFrameRef {
                    msg_id: self.buf[0],
                    flags: self.buf[3],
                    seq: self.buf[4],
                    payload: &self.buf[SDLP_HEADER_LEN..n - SDLP_CRC_LEN],
                };
                on_event(Ok(frame));
            }
            other => {
                if let Some(err) = self.append_unescaped(other) {
                    on_event(Err(err));
                }
            }
        }
    }

    /// Stream an arbitrary slice of UART5 bytes into the decoder with zero heap allocations.
    pub fn feed_bytes_ref<F>(&mut self, bytes: &[u8], mut on_event: F)
    where
        F: FnMut(Result<SdlpFrameRef<'_>, SdlpError>),
    {
        for &b in bytes {
            self.feed_byte_ref(b, &mut on_event);
        }
    }

    /// Feed a single byte, returning an owned [`SdlpFrame`] or [`SdlpError`] when produced.
    pub fn push_byte(&mut self, byte: u8) -> Option<Result<SdlpFrame, SdlpError>> {
        let mut out = None;
        self.feed_byte_ref(byte, |res| {
            out = Some(res.map(SdlpFrameRef::to_owned));
        });
        out
    }

    /// Feed a slice of bytes, collecting all CRC-verified frames (malformed frames are counted
    /// in [`Self::stats`] and discarded cleanly).
    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<SdlpFrame> {
        let mut frames = Vec::new();
        self.feed_bytes_ref(bytes, |res| {
            if let Ok(frame) = res {
                frames.push(frame.to_owned());
            }
        });
        frames
    }
}

/// Encode an SDLP frame onto the wire with leading & trailing `0x7E` delimiters, literal `0x7D`
/// byte stuffing, and big-endian CRC-16/KERMIT.
pub fn encode_sdlp_frame(
    msg_id: u8,
    flags: u8,
    seq: u8,
    payload: &[u8],
) -> Result<Vec<u8>, SdlpError> {
    if payload.len() > SDLP_MAX_PAYLOAD_LEN {
        return Err(SdlpError::PayloadTooLarge(payload.len()));
    }
    let total_len = SDLP_MIN_FRAME_LEN + payload.len();
    let mut raw = Vec::with_capacity(total_len);
    raw.push(msg_id);
    raw.extend_from_slice(&(total_len as u16).to_be_bytes());
    raw.push(flags);
    raw.push(seq);
    raw.extend_from_slice(payload);
    let crc = sdlp_crc16(&raw);
    raw.extend_from_slice(&crc.to_be_bytes());

    let mut wire = Vec::with_capacity(total_len + 4);
    wire.push(SDLP_FRAME_SEP);
    for b in raw {
        if b == SDLP_FRAME_ESC || b == SDLP_FRAME_SEP {
            wire.push(SDLP_FRAME_ESC);
        }
        wire.push(b);
    }
    wire.push(SDLP_FRAME_SEP);
    Ok(wire)
}
