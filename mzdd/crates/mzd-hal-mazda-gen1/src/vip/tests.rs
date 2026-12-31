// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit and golden real-car VIP SPI wire replay tests for `vip::*`.

pub(super) use super::*;
pub(super) use mzd_protocol::*;
pub(super) use mzdd_core::bus::{
    AmpStatus2Snapshot, HwBusCommand, HwBusEvent, VipGpioStatusSnapshot, VipPowerDiagEvent,
};

mod audio_and_hud;
mod body_adas_warnings;
mod core_and_traces;
mod eco_and_settings;

/// Encode a `VipMessage` into a 20-byte checksummed SPI wire frame and decode it back through
/// `VipFrame::decode` so every test exercises the real checksummed wire boundary.
pub(super) fn roundtrip_wire(msg_id: u16, payload: &[u8]) -> VipMessage {
    let raw = VipMessage::new(msg_id, payload).encode();
    let VipFrame::Data(decoded) = VipFrame::decode(&raw) else {
        panic!("invalid checksum for 0x{msg_id:04x}");
    };
    decoded
}

/// Parse a 20-byte (40-hex-char) raw VIP SPI frame string.
pub(super) fn parse_hex20(hex: &str) -> [u8; VIP_FRAME_LEN] {
    let clean: String = hex.chars().filter(|c| !c.is_whitespace()).collect();
    assert_eq!(clean.len(), VIP_FRAME_LEN * 2, "bad hex frame: {hex}");
    let mut out = [0u8; VIP_FRAME_LEN];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&clean[i * 2..i * 2 + 2], 16).unwrap();
    }
    out
}

/// Decode a 20-byte hex SPI wire frame into a checksum-verified `VipMessage`.
pub(super) fn parse_vip_hex(hex: &str) -> VipMessage {
    let raw = parse_hex20(hex);
    match VipFrame::decode(&raw) {
        VipFrame::Data(m) => m,
        other => panic!("expected Data frame for {hex}, got {other:?}"),
    }
}

/// Encode raw bytes as lowercase hex string.
pub(super) fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
