// SPDX-License-Identifier: GPL-3.0-or-later
//! Mazda Gen-1 SW1..SW4 resistor-ladder key mapping and owning [`VipSwitchTracker`] controller
//! (pressed-key deduplication, rotary step deltas, monotonic input sequencing, and once-per-ID
//! logging for unmapped/fault switch MsgIDs).

use mzd_protocol::{CarKey, MzdInputEvent, RotaryId};
use mzdd_core::bus::HwBusEvent;

/// Owning sub-controller for VIP rotary encoders, resistor-ladder buttons (`0x008b..=0x00bb`),
/// all-released events (`0x008a`), and once-per-ID unmapped/fault switch logging.
#[derive(Debug)]
pub(super) struct VipSwitchTracker {
    pressed_buttons: Vec<CarKey>,
    input_seq: u32,
    /// Bitmask covering `0x008b..=0x00bb` (49 IDs) for once-per-ID loud logging of
    /// unmapped VIP switch / resistor-ladder fault MsgIDs (zero heap allocations).
    unmapped_switch_logged_mask: u64,
}

impl VipSwitchTracker {
    pub(super) fn new() -> Self {
        Self {
            pressed_buttons: Vec::with_capacity(8),
            input_seq: 0,
            unmapped_switch_logged_mask: 0,
        }
    }

    #[inline]
    pub(super) const fn unmapped_seen_mask(&self) -> u64 {
        self.unmapped_switch_logged_mask
    }

    fn next_seq(&mut self) -> u32 {
        self.input_seq = self.input_seq.wrapping_add(1);
        self.input_seq
    }

    pub(super) fn handle_rotary(
        &mut self,
        id: RotaryId,
        clockwise: bool,
        payload: &[u8],
        now_ms: u64,
        out: &mut Vec<HwBusEvent>,
    ) {
        let steps = i16::from(payload.first().copied().unwrap_or(1).clamp(1, 16));
        let delta = if clockwise { steps } else { -steps };
        let seq = self.next_seq();
        out.push(HwBusEvent::Input(MzdInputEvent::rotary(
            now_ms as u32,
            id,
            delta,
            seq,
        )));
    }

    pub(super) fn release_all(&mut self, now_ms: u64, out: &mut Vec<HwBusEvent>) {
        let released = std::mem::take(&mut self.pressed_buttons);
        for key in released {
            let seq = self.next_seq();
            out.push(HwBusEvent::Input(MzdInputEvent::button(
                now_ms as u32,
                key,
                false,
                seq,
            )));
        }
    }

    pub(super) fn handle_switch(
        &mut self,
        msg_id: u16,
        payload_len: u8,
        payload: &[u8],
        now_ms: u64,
        out: &mut Vec<HwBusEvent>,
    ) {
        let key = map_vip_switch_msgid(msg_id);
        let pressed = payload.first().copied().unwrap_or(1) != 0;
        if let Some(key) = key {
            if pressed {
                if !self.pressed_buttons.contains(&key) && self.pressed_buttons.len() < 24 {
                    self.pressed_buttons.push(key);
                    out.push(HwBusEvent::VipSwitchRaw {
                        msg_id,
                        key: Some(key),
                        pressed: true,
                    });
                    let seq = self.next_seq();
                    out.push(HwBusEvent::Input(MzdInputEvent::button(
                        now_ms as u32,
                        key,
                        true,
                        seq,
                    )));
                }
            } else if let Some(pos) = self.pressed_buttons.iter().position(|&k| k == key) {
                self.pressed_buttons.remove(pos);
                out.push(HwBusEvent::VipSwitchRaw {
                    msg_id,
                    key: Some(key),
                    pressed: false,
                });
                let seq = self.next_seq();
                out.push(HwBusEvent::Input(MzdInputEvent::button(
                    now_ms as u32,
                    key,
                    false,
                    seq,
                )));
            }
        } else {
            out.push(HwBusEvent::VipSwitchRaw {
                msg_id,
                key: None,
                pressed,
            });
            let bit = 1u64 << (msg_id - 0x008b);
            if (self.unmapped_switch_logged_mask & bit) == 0 {
                self.unmapped_switch_logged_mask |= bit;
                if is_vip_switch_fault_msgid(msg_id) {
                    eprintln!(
                        "mzd-vip: switch resistor-ladder fault/reserved MsgID 0x{msg_id:04x} (len={payload_len} payload={payload:02x?})"
                    );
                } else {
                    eprintln!(
                        "mzd-vip: unrecognized VIP switch MsgID 0x{msg_id:04x} (len={payload_len} payload={payload:02x?}); unmapped to CarKey"
                    );
                }
            }
        }
    }
}

/// Returns `true` for Mazda Gen-1 SW1..SW3 resistor-ladder fault/gap MsgIDs (`0x0095..=0x0097`,
/// `0x00a2..=0x00a4`, `0x00af..=0x00b1`) inside the `0x008b..=0x00bb` switch range.
#[inline]
pub const fn is_vip_switch_fault_msgid(msg_id: u16) -> bool {
    matches!(
        msg_id,
        0x0095..=0x0097 | 0x00a2..=0x00a4 | 0x00af..=0x00b1
    )
}

/// Live-verified Mazda Gen-1 SW1..SW4 resistor-ladder MsgID map (fault IDs stay `None`).
///
/// Key provenance verified against live Mazda3 captures and Stock 3-button diagnostic chords:
/// - `0x0090` (`SW1Button6`): steering-wheel Mute (`CarKey::SwcMute`)
/// - `0x0091` (`SW1Button7`): steering-wheel Vol- (`CarKey::SwcVolDown`)
/// - `0x0092` (`SW1Button8`): steering-wheel Seek+ (`CarKey::SwcTrackNext`)
/// - `0x0093` (`SW1Button9`): steering-wheel Seek- (`CarKey::SwcTrackPrev`)
/// - `0x0094` (`SW1Button10`): center-console Volume-Knob Mute push (`CarKey::SwcMute`)
/// - `0x00a7` (`SW3Button3`): center-console Music `♪` (`CarKey::Music`)
/// - `0x00a8` (`SW3Button4`): center-console Nav `▲` (`CarKey::Nav`)
/// - `0x00a9` (`SW3Button5`): center-console Favorites `★` (`CarKey::Favorites`; `0x00b6` alias)
/// - `0x00b2` (`SW4Button1`): center-console Home (`CarKey::Home`)
/// - `0x00b3` (`SW4Button2`): center-console Back (`CarKey::Back`)
pub const fn map_vip_switch_msgid(msg_id: u16) -> Option<CarKey> {
    match msg_id {
        0x008b | 0x0091 => Some(CarKey::SwcVolDown),
        0x008c => Some(CarKey::SwcVolUp),
        0x008d | 0x0092 => Some(CarKey::SwcTrackNext),
        0x008e | 0x0093 => Some(CarKey::SwcTrackPrev),
        0x008f | 0x00a7 | 0x00b5 => Some(CarKey::Music),
        0x0090 | 0x0094 => Some(CarKey::SwcMute),
        0x0098 => Some(CarKey::SwcVoice),
        0x0099 => Some(CarKey::SwcCallAnswer),
        0x009a => Some(CarKey::SwcCallHangup),
        0x009b | 0x00b3 => Some(CarKey::Back),
        0x009d | 0x00aa => Some(CarKey::CommanderUp),
        0x009e | 0x00ab => Some(CarKey::CommanderPush),
        0x009f | 0x00ac => Some(CarKey::CommanderDown),
        0x00a0 | 0x00ad => Some(CarKey::CommanderLeft),
        0x00a1 | 0x00ae => Some(CarKey::CommanderRight),
        0x00a8 | 0x00b4 => Some(CarKey::Nav),
        0x00a9 | 0x00b6 => Some(CarKey::Favorites),
        0x00b2 => Some(CarKey::Home),
        _ => None,
    }
}
