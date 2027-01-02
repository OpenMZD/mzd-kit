// SPDX-License-Identifier: GPL-3.0-or-later
//! 20-byte Renesas VIP SPI wire codec (`VipMessage`, `VipFrame`), continuation PID-mask helpers,
//! calibrated ATOD battery decoder, door-unlock matcher, and ACK/retry `VipSpiFramer`.

use super::constants::{
    FRAME_ACK, FRAME_IDLE, FRAME_NACK, MSG_ATOD_REQUEST_1, MSG_ATOD_RESPONSE_1, MSG_HB_RESP,
    MSG_MAP_NORMAL_MODE, MSG_MAP_POWERDOWN_READY, MSG_POWER_HOLD, MSG_SPI_COMM_READY,
    MSG_SYS_HELLO, VIP_FRAME_LEN,
};
use mzd_protocol::MAX_PLAUSIBLE_BATTERY_MV;
use std::collections::VecDeque;

/// Decoded 20-byte VIP SPI message (stack-allocated, zero heap allocations).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VipMessage {
    pub msg_id: u16,
    pub len: u8,
    pub payload: [u8; 16],
}

impl VipMessage {
    pub const fn new(msg_id: u16, data: &[u8]) -> Self {
        let mut payload = [0u8; 16];
        let n = if data.len() > 16 { 16 } else { data.len() };
        let mut i = 0;
        while i < n {
            payload[i] = data[i];
            i += 1;
        }
        Self {
            msg_id,
            len: n as u8,
            payload,
        }
    }

    #[inline]
    pub fn payload_slice(&self) -> &[u8] {
        &self.payload[..usize::from(self.len).min(16)]
    }

    /// Format this VIP frame as compact `<msgid_hex>:<payload_hex>` (e.g. `0187:a04d0201`)
    /// for flight-recorder wire telemetry.
    pub fn format_wire_hex(&self) -> String {
        format!(
            "{:04x}:{}",
            self.msg_id,
            mzdd_core::bus::format_hex_bytes(self.payload_slice())
        )
    }

    pub fn encode(&self) -> [u8; VIP_FRAME_LEN] {
        let mut frame = [0u8; VIP_FRAME_LEN];
        let id_bytes = self.msg_id.to_le_bytes();
        frame[0] = id_bytes[0];
        frame[1] = id_bytes[1];
        let n = usize::from(self.len).min(16);
        frame[2] = n as u8;
        frame[3..3 + n].copy_from_slice(&self.payload[..n]);
        let mut sum: u8 = 0;
        for &b in &frame[..19] {
            sum = sum.wrapping_add(b);
        }
        frame[19] = sum;
        frame
    }

    pub const fn empty(msg_id: u16) -> Self {
        Self::new(msg_id, &[])
    }

    pub const fn ascii_bool(msg_id: u16, enabled: bool) -> Self {
        Self::new(msg_id, &[if enabled { b'1' } else { b'0' }])
    }
}

/// Exact ordered Mazda Gen-1 VIP SPI cold-boot / hot-kexec startup handshake frames:
/// 1. `MSG_HB_RESP` (`0x0030`, empty) — feeds the VIP watchdog first on hot-kexec
/// 2. `MSG_POWER_HOLD` (`0x0043`, `"1"`)
/// 3. `MSG_MAP_NORMAL_MODE` (`0x0050`, `"1"`)
/// 4. `MSG_MAP_POWERDOWN_READY` (`0x0051`, `"0"`)
/// 5. `MSG_SYS_HELLO` (`0x0002`, empty)
/// 6. `MSG_SPI_COMM_READY` (`0x0160`, empty)
pub const fn startup_handshake_messages() -> [VipMessage; 6] {
    [
        VipMessage::empty(MSG_HB_RESP),
        VipMessage::ascii_bool(MSG_POWER_HOLD, true),
        VipMessage::ascii_bool(MSG_MAP_NORMAL_MODE, true),
        VipMessage::ascii_bool(MSG_MAP_POWERDOWN_READY, false),
        VipMessage::empty(MSG_SYS_HELLO),
        VipMessage::empty(MSG_SPI_COMM_READY),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VipFrame {
    Idle,
    Ack,
    Nack,
    Data(VipMessage),
    InvalidChecksum,
}

impl VipFrame {
    pub fn decode(raw: &[u8; VIP_FRAME_LEN]) -> Self {
        if raw[0] == 0x00 && raw[1] == 0x00 && raw[2] == 0x00 {
            return Self::Idle;
        }
        if raw[0] == 0xc1 && raw[1] == 0x03 {
            return Self::Ack;
        }
        if raw[0] == 0xc2 && raw[1] == 0x03 {
            return Self::Nack;
        }
        let mut sum: u8 = 0;
        for &b in &raw[..19] {
            sum = sum.wrapping_add(b);
        }
        if sum != raw[19] {
            return Self::InvalidChecksum;
        }
        let msg_id = u16::from_le_bytes([raw[0], raw[1]]) & 0x03ff;
        let len = raw[2].min(16);
        let mut payload = [0u8; 16];
        payload[..usize::from(len)].copy_from_slice(&raw[3..3 + usize::from(len)]);
        Self::Data(VipMessage {
            msg_id,
            len,
            payload,
        })
    }
}

/// Parse a 1- or 2-byte continuation PID bitmask (`b0` bit 7 = continuation; 15-bit mask total).
pub fn parse_continuation_pid_mask(data: &[u8]) -> Option<(u16, usize)> {
    let b0 = *data.first()?;
    if (b0 & 0x80) != 0 {
        let b1 = *data.get(1)?;
        Some((u16::from(b0 & 0x7f) | (u16::from(b1) << 7), 2))
    } else {
        Some((u16::from(b0 & 0x7f), 1))
    }
}

/// Validate a single-byte PID mask (`payload[0]`) with slot 0 (`bit 0`) set and the 2-byte
/// continuation bit (`0x80`) clear (`0x0101` `0x0F`, `0x0151` `0x7F`, `0x0167`).
#[inline]
pub(super) fn validate_slot0_1b_mask(payload: &[u8], min_len: usize) -> bool {
    payload.len() >= min_len && (payload[0] & 0x80) == 0 && (payload[0] & 0x01) != 0
}

#[inline]
pub(super) const fn decode_amp_bool_flag(val: u8) -> Option<bool> {
    match val {
        0 => Some(false),
        1 => Some(true),
        _ => None, // SNA (e.g. 0xFF) or invalid
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtodCalibration {
    pub msg_id: u16,
    pub byte_offset: u8,
    pub scale_num: u32,
    pub scale_den: u32,
    pub offset_mv: i32,
}

impl Default for AtodCalibration {
    fn default() -> Self {
        // Two-point bench-verified Mazda Gen-1 CMU calibration
        // (matching `bsp/mazda-gen1/atod-calibration.json`: 18.367 mV/LSB + 186 mV).
        Self {
            msg_id: MSG_ATOD_RESPONSE_1,
            byte_offset: 0,
            scale_num: 18_367,
            scale_den: 1_000,
            offset_mv: 186,
        }
    }
}

impl AtodCalibration {
    pub fn decode_mv(&self, msg: &VipMessage) -> Option<u16> {
        if msg.msg_id != self.msg_id || self.scale_den == 0 {
            return None;
        }
        let p = msg.payload_slice();
        let off = usize::from(self.byte_offset);
        let lo = *p.get(off)?;
        let hi = *p.get(off + 1)?;
        let raw = u16::from_le_bytes([lo, hi]);
        if raw == 0 || raw == 0xffff {
            return None;
        }
        let den = u64::from(self.scale_den);
        let scaled = ((u64::from(raw) * u64::from(self.scale_num) + den / 2) / den) as i64
            + i64::from(self.offset_mv);
        if scaled < 5_000 || scaled > i64::from(MAX_PLAUSIBLE_BATTERY_MV) {
            return None;
        }
        Some(scaled as u16)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DoorUnlockRule {
    pub msg_id: u16,
    pub byte_offset: u8,
    pub mask: u8,
}

impl DoorUnlockRule {
    pub fn matches(&self, msg: &VipMessage) -> bool {
        if msg.msg_id != self.msg_id || self.mask == 0 {
            return false;
        }
        msg.payload_slice()
            .get(usize::from(self.byte_offset))
            .is_some_and(|&b| (b & self.mask) != 0)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum TxCtrlKind {
    #[default]
    Normal,
    Ack,
    Nack,
}

/// Per-IRQ Renesas VIP SPI wire framer:
/// - Exactly one 20-byte full-duplex transfer per `GPIO42` falling-edge IRQ
/// - Sends `FRAME_ACK` / `FRAME_NACK` on the NEXT IRQ after RX `Data` / `InvalidChecksum`
/// - Retries unacknowledged TX data once before advancing `in_flight`
/// - Tracks `vip_link_ready` once VIP returns `Ack` or `Data`
/// - Suppresses `0x0030` VIP heartbeats and `0x0080` ATOD polls immediately once `0x0043='0'`
///   (`MSG_POWER_HOLD` off) is enqueued, resuming immediately if `0x0043='1'` is re-asserted.
#[derive(Debug, Default)]
pub struct VipSpiFramer {
    tx_ctrl_kind: TxCtrlKind,
    awaiting_ack: bool,
    in_flight: Option<VipMessage>,
    send_count: u8,
    tx_queue: VecDeque<VipMessage>,
    vip_link_ready: bool,
    heartbeats_suppressed: bool,
}

impl VipSpiFramer {
    pub fn new() -> Self {
        Self {
            tx_queue: VecDeque::with_capacity(64),
            ..Self::default()
        }
    }

    pub fn enqueue(&mut self, msg: VipMessage) {
        if msg.msg_id == MSG_POWER_HOLD {
            match msg.payload_slice() {
                b"0" => {
                    self.heartbeats_suppressed = true;
                    self.tx_queue
                        .retain(|m| !matches!(m.msg_id, MSG_HB_RESP | MSG_ATOD_REQUEST_1));
                }
                b"1" => self.heartbeats_suppressed = false,
                _ => {}
            }
        } else if self.heartbeats_suppressed
            && matches!(msg.msg_id, MSG_HB_RESP | MSG_ATOD_REQUEST_1)
        {
            return;
        }
        if self.tx_queue.len() < 64 {
            self.tx_queue.push_back(msg);
        }
    }

    pub fn enqueue_startup_handshake(&mut self) {
        for msg in startup_handshake_messages() {
            self.enqueue(msg);
        }
    }

    pub fn tx_queue_len(&self) -> usize {
        self.tx_queue.len() + usize::from(self.in_flight.is_some())
    }

    pub const fn is_link_ready(&self) -> bool {
        self.vip_link_ready
    }

    /// True once `0x0043 = '0'` (`MSG_POWER_HOLD` release) has been enqueued for sleep and
    /// `0x0030` VIP heartbeats / `0x0080` ATOD polls must cease until `0x0043 = '1'` resumes.
    pub const fn heartbeats_suppressed(&self) -> bool {
        self.heartbeats_suppressed
    }

    /// Build the 20-byte TX buffer for the next VIP `GPIO42` IRQ transfer.
    pub fn next_tx_frame(&mut self) -> ([u8; VIP_FRAME_LEN], bool) {
        match self.tx_ctrl_kind {
            TxCtrlKind::Ack => return (FRAME_ACK, false),
            TxCtrlKind::Nack => return (FRAME_NACK, false),
            TxCtrlKind::Normal => {}
        }
        if !self.awaiting_ack {
            if self.in_flight.is_none() {
                if let Some(msg) = self.tx_queue.pop_front() {
                    self.in_flight = Some(msg);
                    self.send_count = 0;
                }
            }
            if let Some(ref msg) = self.in_flight {
                return (msg.encode(), true);
            }
        }
        (FRAME_IDLE, false)
    }

    /// Decode the 20-byte RX buffer from `SPI_IOC_MESSAGE(1)` and advance ACK/retry state.
    pub fn on_rx_frame(&mut self, raw: &[u8; VIP_FRAME_LEN], sent_data: bool) -> VipFrame {
        let decoded = VipFrame::decode(raw);
        let pop_in_flight = self.awaiting_ack
            && self.in_flight.is_some()
            && (matches!(decoded, VipFrame::Ack) || self.send_count > 1);

        match decoded {
            VipFrame::Idle | VipFrame::Nack => {
                self.tx_ctrl_kind = TxCtrlKind::Normal;
            }
            VipFrame::Ack => {
                self.vip_link_ready = true;
                self.tx_ctrl_kind = TxCtrlKind::Normal;
            }
            VipFrame::InvalidChecksum => {
                self.tx_ctrl_kind = TxCtrlKind::Nack;
            }
            VipFrame::Data(_) => {
                self.vip_link_ready = true;
                self.tx_ctrl_kind = TxCtrlKind::Ack;
            }
        }

        if sent_data {
            self.awaiting_ack = true;
            self.send_count = self.send_count.saturating_add(1);
        } else {
            self.awaiting_ack = false;
        }

        if pop_in_flight {
            self.in_flight = None;
            self.send_count = 0;
        }

        decoded
    }
}
