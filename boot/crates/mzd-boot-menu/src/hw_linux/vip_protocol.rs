// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-safe Renesas VIP MCU SPI frame codec, stop-and-wait link state machine,
//! Commander-only input decoder, and bounded burst drain.

#![forbid(unsafe_code)]

use super::gpio_lvds::{
    compute_lvds_brightness_level, HEC_DIMMER_DEFAULT_PCT, HEC_DIMMER_MAX_PCT,
    LVDS_BRIGHTNESS_WAKE_SAFE,
};
use crate::state::MenuInput;
use std::collections::VecDeque;
use std::time::Duration;

/// Strictly permitted Renesas VIP MCU SPI bus (`ecspi2 @ 0x0200c000`).
pub const VIP_SPI_DEV: &str = "/dev/spidev1.0";
pub const VIP_SPI_SPEED_HZ: u32 = 4_000_000;
pub const VIP_SPI_MODE: u8 = 3;
pub const VIP_FRAME_LEN: usize = 20;
pub const VIP_IRQ_GPIO: u32 = 42;
/// Ordered `/sys/class/gpio/<name>` aliases for `VIP_IRQ_GPIO` (`gpio42`).
pub const VIP_IRQ_ALIASES: [&str; 3] = ["VIP Interrupt", "SPI Interrupt", "gpio42"];

/// Verified Renesas VIP SPI control frames & MsgIDs.
pub const VIP_FRAME_IDLE: [u8; VIP_FRAME_LEN] = [0u8; VIP_FRAME_LEN];
pub const VIP_FRAME_ACK: [u8; VIP_FRAME_LEN] = [
    0xc1, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];
pub const VIP_FRAME_NACK: [u8; VIP_FRAME_LEN] = [
    0xc2, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

pub const VIP_MSG_SYS_HELLO: u16 = 0x0002;
pub const VIP_MSG_HB_RESP: u16 = 0x0030;
pub const VIP_MSG_HB_REQ: u16 = 0x0031;
pub const VIP_MSG_POWER_HOLD: u16 = 0x0043;
pub const VIP_MSG_MAP_NORMAL_MODE: u16 = 0x0050;
pub const VIP_MSG_MAP_POWERDOWN_READY: u16 = 0x0051;
pub const VIP_MSG_CAN_DAY_MODE: u16 = 0x00e0;
pub const VIP_MSG_HEC_ILLUMINATION_STATUS: u16 = 0x0118;
pub const VIP_MSG_SPI_COMM_READY: u16 = 0x0160;
/// Renesas VIP 12 V battery ADC channel request/response (verified on DPS-150 Mazda Gen-1 silicon).
pub const VIP_MSG_ATOD_REQUEST_1: u16 = 0x0080;
pub const VIP_MSG_ATOD_RESPONSE_1: u16 = 0x0081;
pub const VIP_ATOD_BATTERY_CHANNEL: u8 = 0x03;
/// Verified Stock `74.00.324A` Mazda Gen-1 physical `★` Favorites button (`SW3Button5` = `KEY_T`).
pub const VIP_MSG_FAVORITES_BTN: u16 = 0x00a9;
/// Legacy `KEY_F3` switch ID accepted alongside `0x00a9` for backwards compatibility.
pub const VIP_MSG_FAVORITES_BTN_LEGACY: u16 = 0x00b6;

/// Safe inter-frame pacing delay (ms) between consecutive blind VIP SPI frames when `VIP_IRQ`
/// (`gpio42`) is unexported (e.g., Stock `3.0.35` Stage 2), preventing 50 us back-to-back SPI
/// bursts from outrunning Renesas VIP MCU DMA re-arm after `VIP_FRAME_ACK`.
pub const VIP_BLIND_POLL_INTER_FRAME_DELAY_MS: u64 = 2;

/// Maximum consecutive VIP SPI frames drained per `pump_vip_burst()` call under live-car CAN load
/// (23+ full stop-and-wait Data+ACK pairs in one burst, keeping `DO_WDI` well inside its 350 ms
/// cadence while draining ~20+ queued vehicle CAN frames + Commander events without stalling).
pub const VIP_PUMP_MAX_BURST: usize = 48;

/// Idle sleep interval (ms) between menu iterations when VIP SPI is idle and no UI redraw ran
/// (cut from 16 ms -> 4 ms for `< 8 ms` Commander responsiveness when idle).
pub const VIP_MENU_IDLE_SLEEP_MS: u64 = 4;

/// Return the inter-frame pacing delay between consecutive frames in a single `pump_vip` burst:
/// `None` when hardware `VIP_IRQ` paces transfers, `Some(2 ms)` under blind polling.
pub const fn vip_blind_poll_inter_frame_delay(vip_irq_asserted: bool) -> Option<Duration> {
    if vip_irq_asserted {
        None
    } else {
        Some(Duration::from_millis(VIP_BLIND_POLL_INTER_FRAME_DELAY_MS))
    }
}

pub fn vip_checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
}

pub fn encode_vip_frame(msg_id: u16, payload: &[u8]) -> [u8; VIP_FRAME_LEN] {
    let mut frame = [0u8; VIP_FRAME_LEN];
    let id = msg_id.to_le_bytes();
    frame[0] = id[0];
    frame[1] = id[1];
    let len = payload.len().min(16);
    frame[2] = len as u8;
    frame[3..3 + len].copy_from_slice(&payload[..len]);
    frame[19] = vip_checksum(&frame[..19]);
    frame
}

/// Decode Mazda Gen-1 VIP `0x0081` (`MSG_ATOD_RESPONSE_1`) battery channel ADC counts into
/// calibrated millivolts (`18.367 mV/LSB + 186 mV`, plausible automotive rail `5,000..=20,000 mV`).
pub fn decode_vip_atod_battery_mv(payload: &[u8]) -> Option<u16> {
    let lo = *payload.first()?;
    let hi = *payload.get(1)?;
    let raw = u16::from_le_bytes([lo, hi]);
    if raw == 0 || raw == 0xffff {
        return None;
    }
    let mv = ((u64::from(raw) * 18_367 + 500) / 1_000) + 186;
    if !(5_000..=20_000).contains(&mv) {
        return None;
    }
    Some(mv as u16)
}

/// Strictly validate VIP SPI device path (only `/dev/spidev1.0` permitted).
pub fn validate_vip_spi_dev(path: &str) -> Result<(), String> {
    if path != VIP_SPI_DEV {
        return Err(format!(
            "refusing non-VIP SPI path `{path}` (only `{VIP_SPI_DEV}` is permitted)"
        ));
    }
    Ok(())
}

/// Shared pure-safe VIP illumination tracker decoded from `0x00E0` (`MSG_CAN_DAY_MODE`) and
/// `0x0118` (`MSG_HEC_ILLUMINATION_STATUS`) across `mzd-boot-menu` and `mzd-option-a2-ffx00`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VipIlluminationState {
    /// Authoritative CAN Day/Night state (`Some(true)` = Night, `Some(false)` = Day) latched from
    /// `0x00e0` (`VIP_MSG_CAN_DAY_MODE`, active-high Day bit 0) so `0x00e0` and `0x0118` never
    /// fight or oscillate UART1 brightness frames.
    pub can_day_mode_night: Option<bool>,
    /// Latest HEC cluster dimmer percentage (`0..=100`; `None` until `0x0118` or 2-byte `0x00e0`).
    pub last_dimmer_pct: Option<u8>,
    /// Latest computed Stock `74.00.324A` LVDS PWM target (`None` until first illumination frame).
    pub desired_lvds_brightness: Option<u16>,
}

impl VipIlluminationState {
    /// Decode Mazda VIP `0x00E0` (`MSG_CAN_DAY_MODE`, active-high Day bit 0: `0x01 = Day`,
    /// `0x00 = Night`) with optional dimmer byte `payload[1]`.
    pub fn on_can_day_mode(&mut self, payload: &[u8]) -> Option<u16> {
        let b0 = *payload.first()?;
        let night_mode = (b0 & 0x01) == 0;
        self.can_day_mode_night = Some(night_mode);
        let dimmer = match payload.get(1).copied() {
            Some(d) => {
                let clamped = d.min(HEC_DIMMER_MAX_PCT);
                self.last_dimmer_pct = Some(clamped);
                clamped
            }
            None => self.last_dimmer_pct.unwrap_or(HEC_DIMMER_DEFAULT_PCT),
        };
        let pwm = compute_lvds_brightness_level(night_mode, dimmer);
        self.desired_lvds_brightness = Some(pwm);
        Some(pwm)
    }

    /// Decode Mazda HEC `0x0118` (`MSG_HEC_ILLUMINATION_STATUS`, 11 bytes, `payload[0] & 0x01 != 0`):
    /// `[3]=headlights`, `[4]=dimmer_pct (28..=100)`, `[5]=dimmer_cancel`.
    /// Honors authoritative `0x00E0` Day/Night when latched; before first `0x00E0` falls back to
    /// `headlights && !dimmer_cancel`. When `dimmer_cancel` is active in Day mode, uses full
    /// daytime brightness (`100%` -> `DP5 = 9_800`).
    pub fn on_hec_illumination(&mut self, payload: &[u8]) -> Option<u16> {
        if payload.len() < 11 || (payload[0] & 0x01) == 0 {
            return None;
        }
        let headlights = payload[3] != 0;
        let dimmer_pct = payload[4].min(HEC_DIMMER_MAX_PCT);
        let dimmer_cancel = payload[5] != 0;
        self.last_dimmer_pct = Some(dimmer_pct);
        let night_mode = self
            .can_day_mode_night
            .unwrap_or(headlights && !dimmer_cancel);
        let effective_dimmer = if !night_mode && dimmer_cancel {
            HEC_DIMMER_MAX_PCT
        } else {
            dimmer_pct
        };
        let pwm = compute_lvds_brightness_level(night_mode, effective_dimmer);
        self.desired_lvds_brightness = Some(pwm);
        Some(pwm)
    }

    /// Dispatch a VIP RX `(msg_id, payload)` if it is `0x00E0` or `0x0118`.
    pub fn on_vip_msg(&mut self, msg_id: u16, payload: &[u8]) -> Option<u16> {
        match msg_id {
            VIP_MSG_CAN_DAY_MODE => self.on_can_day_mode(payload),
            VIP_MSG_HEC_ILLUMINATION_STATUS => self.on_hec_illumination(payload),
            _ => None,
        }
    }

    /// Effective cold-wake PWM (`desired_lvds_brightness` if observed, otherwise daytime-readable
    /// `LVDS_BRIGHTNESS_WAKE_SAFE`).
    #[inline]
    pub const fn wake_brightness(self) -> u16 {
        match self.desired_lvds_brightness {
            Some(pwm) => pwm,
            None => LVDS_BRIGHTNESS_WAKE_SAFE,
        }
    }
}

/// Pure-safe Renesas VIP SPI stop-and-wait link + Commander-only input decoder.
#[derive(Debug, Default)]
pub struct VipMenuLink {
    tx_queue: VecDeque<[u8; VIP_FRAME_LEN]>,
    in_flight: Option<[u8; VIP_FRAME_LEN]>,
    awaiting_ack: bool,
    send_count: u8,
    tx_ctrl_kind: u8,
    pressed_msg_ids: Vec<u16>,
    logged_unknown_sw: Vec<u16>,
    last_rx_bad_checksum: bool,
    pub back_pressed_seen: bool,
    pub illumination: VipIlluminationState,
    pub last_dimmer_pct: u8,
    pub desired_lvds_brightness: Option<u16>,
    /// Latest calibrated 12 V automotive battery rail reading (`mV`) decoded from VIP `0x0081`.
    pub last_battery_mv: Option<u16>,
    pub rx_acks: u64,
    pub rx_valid: u64,
    pub transfers: u64,
    pub cs_change: u8,
    cs_fallback_done: bool,
}

impl VipMenuLink {
    pub fn new() -> Self {
        Self::default()
    }

    /// Seed illumination state already observed before menu entry (e.g. during PID-1 VIP keepalive).
    pub fn seed_illumination(&mut self, state: VipIlluminationState) {
        self.illumination = state;
        self.last_dimmer_pct = state.last_dimmer_pct.unwrap_or(0);
        self.desired_lvds_brightness = state.desired_lvds_brightness;
    }

    #[cfg(test)]
    pub(super) fn tx_ctrl_kind(&self) -> u8 {
        self.tx_ctrl_kind
    }

    pub fn enqueue(&mut self, frame: [u8; VIP_FRAME_LEN]) {
        if self.tx_queue.len() < 32 {
            self.tx_queue.push_back(frame);
        }
    }

    pub fn enqueue_startup_handshake(&mut self) {
        self.enqueue_heartbeat();
        self.enqueue(encode_vip_frame(VIP_MSG_POWER_HOLD, b"1"));
        self.enqueue(encode_vip_frame(VIP_MSG_MAP_NORMAL_MODE, b"1"));
        self.enqueue(encode_vip_frame(VIP_MSG_MAP_POWERDOWN_READY, b"0"));
        self.enqueue(encode_vip_frame(VIP_MSG_SYS_HELLO, &[]));
        self.enqueue(encode_vip_frame(VIP_MSG_SPI_COMM_READY, &[]));
        self.enqueue_battery_poll();
    }

    /// Queue a single Renesas VIP `0x0080` ATOD battery channel 3 poll frame.
    pub fn enqueue_battery_poll(&mut self) {
        self.enqueue(encode_vip_frame(
            VIP_MSG_ATOD_REQUEST_1,
            &[VIP_ATOD_BATTERY_CHANNEL],
        ));
    }

    /// Minimal early-boot VIP SPI handshake (`0x0002` + `0x0160` `MSG_SPI_COMM_READY` + `0x0030`)
    /// verified on live Mazda Gen-1 silicon: VIP switch MsgIDs (`0x00b3` Back, dev `0x009b`) are
    /// RX edge-only and require `0x0160` before reporting presses. Adds `< 2 ms` with `probe_ms=0`
    /// and never touches DRM.
    pub fn enqueue_early_probe_handshake(&mut self) {
        self.enqueue(encode_vip_frame(VIP_MSG_SYS_HELLO, &[]));
        self.enqueue(encode_vip_frame(VIP_MSG_SPI_COMM_READY, &[]));
        self.enqueue_heartbeat();
    }

    pub fn enqueue_heartbeat(&mut self) {
        self.enqueue(encode_vip_frame(VIP_MSG_HB_RESP, &[]));
    }

    pub fn next_tx_frame(&mut self) -> ([u8; VIP_FRAME_LEN], bool) {
        if self.tx_ctrl_kind == 1 {
            return (VIP_FRAME_ACK, false);
        }
        if self.tx_ctrl_kind == 2 {
            return (VIP_FRAME_NACK, false);
        }
        if !self.awaiting_ack {
            if self.in_flight.is_none() {
                if let Some(frame) = self.tx_queue.pop_front() {
                    self.in_flight = Some(frame);
                    self.send_count = 0;
                }
            }
            if let Some(frame) = self.in_flight {
                return (frame, true);
            }
        }
        (VIP_FRAME_IDLE, false)
    }

    /// True iff the stop-and-wait VIP link needs another immediate SPI transfer (to send a
    /// pending `ACK`/`NACK`, transmit a queued command, or clock out VIP's `ACK` for an in-flight
    /// command).
    pub fn has_pending_tx(&self) -> bool {
        self.tx_ctrl_kind != 0
            || self.awaiting_ack
            || self.in_flight.is_some()
            || !self.tx_queue.is_empty()
    }

    /// Process one 20-byte RX frame, updating heartbeat/ACK state and emitting any decoded
    /// Commander-only [`MenuInput`] events (strictly zero touch events).
    ///
    /// Returns `true` iff the received frame was non-idle (`!is_idle`).
    pub fn on_rx_frame(
        &mut self,
        raw: &[u8; VIP_FRAME_LEN],
        sent_data: bool,
        out: &mut Vec<MenuInput>,
    ) -> bool {
        self.transfers = self.transfers.saturating_add(1);
        let is_idle = raw[0] == 0x00 && raw[1] == 0x00;
        let is_ack = raw[0] == 0xc1 && raw[1] == 0x03;
        let is_nack = raw[0] == 0xc2 && raw[1] == 0x03;
        self.last_rx_bad_checksum = false;

        let pop_in_flight =
            self.awaiting_ack && self.in_flight.is_some() && (is_ack || self.send_count > 1);

        if is_idle {
            self.tx_ctrl_kind = 0;
        } else if is_ack {
            self.rx_acks = self.rx_acks.saturating_add(1);
            self.tx_ctrl_kind = 0;
        } else if is_nack {
            self.tx_ctrl_kind = 0;
        } else if raw[19] != vip_checksum(&raw[..19]) {
            self.tx_ctrl_kind = 2;
            self.last_rx_bad_checksum = true;
        } else {
            self.rx_valid = self.rx_valid.saturating_add(1);
            self.tx_ctrl_kind = 1;
            let msg_id = u16::from_le_bytes([raw[0], raw[1]]) & 0x03ff;
            let len = (raw[2] as usize).min(16);
            let payload = &raw[3..3 + len];
            self.dispatch_vip_msg(msg_id, payload, out);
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

        if !self.cs_fallback_done && self.transfers >= 12 && self.rx_acks == 0 && self.rx_valid == 0
        {
            self.cs_fallback_done = true;
            self.cs_change = 1;
            self.in_flight = None;
            self.awaiting_ack = false;
            self.send_count = 0;
            self.tx_queue.clear();
            self.enqueue_startup_handshake();
        }
        !is_idle
    }

    fn dispatch_vip_msg(&mut self, msg_id: u16, payload: &[u8], out: &mut Vec<MenuInput>) {
        match msg_id {
            VIP_MSG_HB_REQ => self.enqueue_heartbeat(),
            VIP_MSG_SYS_HELLO => self.enqueue(encode_vip_frame(VIP_MSG_SPI_COMM_READY, &[])),
            VIP_MSG_ATOD_RESPONSE_1 => {
                if let Some(mv) = decode_vip_atod_battery_mv(payload) {
                    self.last_battery_mv = Some(mv);
                }
            }
            VIP_MSG_CAN_DAY_MODE | VIP_MSG_HEC_ILLUMINATION_STATUS => {
                if self.illumination.on_vip_msg(msg_id, payload).is_some() {
                    self.last_dimmer_pct = self.illumination.last_dimmer_pct.unwrap_or(0);
                    self.desired_lvds_brightness = self.illumination.desired_lvds_brightness;
                }
            }
            // Verified-on-car Commander Rotary CW / CCW (`payload[0]` = step count 1..=16)
            0x0086 => {
                let steps = payload.first().copied().unwrap_or(1).clamp(1, 16);
                for _ in 0..steps {
                    out.push(MenuInput::RotateCw);
                }
            }
            0x0087 => {
                let steps = payload.first().copied().unwrap_or(1).clamp(1, 16);
                for _ in 0..steps {
                    out.push(MenuInput::RotateCcw);
                }
            }
            // All buttons released
            0x008a => {
                self.pressed_msg_ids.clear();
                out.push(MenuInput::OkRelease);
            }
            // Verified-on-car Commander switches + ★ Favorites (`0x00a9`, legacy `0x00b6`) (1 = pressed, 0 = released)
            0x009b
            | 0x00b3
            | 0x009d
            | 0x00aa
            | 0x009e
            | 0x00ab
            | 0x009f
            | 0x00ac
            | 0x00a0
            | 0x00ad
            | 0x00a1
            | 0x00ae
            | VIP_MSG_FAVORITES_BTN
            | VIP_MSG_FAVORITES_BTN_LEGACY => self.dispatch_commander_switch(msg_id, payload, out),
            // Log unrecognized VIP switch MsgIDs (`0x0088..=0x00bf`) once per ID on UART2
            // to aid live-car diagnostics (e.g., trim-specific Favorites/switch IDs).
            0x0088..=0x00bf => {
                let b0 = payload.first().copied().unwrap_or(0);
                if b0 != 0
                    && self.logged_unknown_sw.len() < 32
                    && !self.logged_unknown_sw.contains(&msg_id)
                {
                    self.logged_unknown_sw.push(msg_id);
                    eprintln!(
                        "MZD_BOOT_VIP_UNHANDLED_SW: msg_id=0x{msg_id:04x} len={} b0=0x{b0:02x}",
                        payload.len()
                    );
                }
            }
            _ => {}
        }
    }

    fn dispatch_commander_switch(&mut self, msg_id: u16, payload: &[u8], out: &mut Vec<MenuInput>) {
        let pressed = payload.first().copied().unwrap_or(1) != 0;
        if pressed {
            if !self.pressed_msg_ids.contains(&msg_id) {
                if self.pressed_msg_ids.len() < 16 {
                    self.pressed_msg_ids.push(msg_id);
                }
                match msg_id {
                    0x009b | 0x00b3 => {
                        self.back_pressed_seen = true;
                        out.push(MenuInput::Back);
                    }
                    0x009d | 0x00aa => out.push(MenuInput::RotateCcw),
                    0x009f | 0x00ac => out.push(MenuInput::RotateCw),
                    0x00a0 | 0x00ad => out.push(MenuInput::Left),
                    0x00a1 | 0x00ae => out.push(MenuInput::Right),
                    0x009e | 0x00ab => out.push(MenuInput::OkPress),
                    VIP_MSG_FAVORITES_BTN | VIP_MSG_FAVORITES_BTN_LEGACY => {
                        out.push(MenuInput::Favorite)
                    }
                    _ => {}
                }
            }
        } else {
            self.pressed_msg_ids.retain(|&id| id != msg_id);
            if matches!(msg_id, 0x009e | 0x00ab) {
                out.push(MenuInput::OkRelease);
            }
        }
    }
}

/// Result of one bounded [`pump_vip_burst`] Renesas VIP SPI drain cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VipPumpStats {
    pub transfers: usize,
    pub non_idle_rx: usize,
    pub hit_burst_cap: bool,
}

impl VipPumpStats {
    /// True iff VIP had active RX traffic or hit the burst cap (caller should skip idle sleep
    /// and loop immediately to keep draining live-car CAN traffic with zero added latency).
    #[inline]
    pub const fn is_busy(self) -> bool {
        self.hit_burst_cap || self.non_idle_rx > 0
    }
}

/// Drain pending Renesas VIP SPI frames in a single bounded burst, immediately transmitting
/// `VIP_FRAME_ACK`/`VIP_FRAME_NACK` in the same burst. Under Stock `3.0.35` blind polling
/// (`has_hw_irq == false`), probes once after any `ACK`/`NACK` so a stop-and-wait VIP slave
/// (which returns `IDLE` while clocking in our `ACK` and only advances its TX FIFO afterward)
/// empties its live-car CAN backlog without 16 ms/frame stalls. When hardware `VIP_IRQ` is live
/// (`has_hw_irq == true`), `is_irq_asserted()` paces draining directly with zero blind-poll sleeps.
pub fn pump_vip_burst<X, I, S>(
    link: &mut VipMenuLink,
    out_events: &mut Vec<MenuInput>,
    max_burst: usize,
    has_hw_irq: bool,
    mut xfer: X,
    mut is_irq_asserted: I,
    mut sleep: S,
) -> VipPumpStats
where
    X: FnMut(&[u8; VIP_FRAME_LEN], &mut [u8; VIP_FRAME_LEN], u8) -> bool,
    I: FnMut() -> bool,
    S: FnMut(Duration),
{
    let mut rx = [0u8; VIP_FRAME_LEN];
    let mut transfers = 0usize;
    let mut non_idle_rx = 0usize;
    let mut bad_csum_streak = 0usize;
    let cap = max_burst.max(1);
    let mut hit_burst_cap = false;

    loop {
        let (tx, sd) = link.next_tx_frame();
        let sent_ctrl = tx == VIP_FRAME_ACK || tx == VIP_FRAME_NACK;
        let rx_was_non_idle = if xfer(&tx, &mut rx, link.cs_change) {
            let non_idle = link.on_rx_frame(&rx, sd, out_events);
            if non_idle {
                non_idle_rx += 1;
            }
            if link.last_rx_bad_checksum {
                bad_csum_streak += 1;
            } else {
                bad_csum_streak = 0;
            }
            non_idle
        } else {
            break;
        };
        transfers += 1;

        let irq_now = is_irq_asserted();
        let blind_ack_probe = !has_hw_irq && sent_ctrl;
        let keep_draining = irq_now || link.has_pending_tx() || rx_was_non_idle || blind_ack_probe;
        if bad_csum_streak >= 4 {
            break;
        }
        // Never exit with an un-ACKed valid RX frame pending (`tx_ctrl_kind != 0`): allow at most
        // one extra transfer (`cap + 1`) to flush the final `VIP_FRAME_ACK`/`VIP_FRAME_NACK`.
        if transfers >= cap && (link.tx_ctrl_kind == 0 || transfers > cap) {
            hit_burst_cap = keep_draining;
            break;
        }
        if !keep_draining {
            break;
        }
        if let Some(gap) = vip_blind_poll_inter_frame_delay(irq_now) {
            sleep(gap);
        }
    }

    VipPumpStats {
        transfers,
        non_idle_rx,
        hit_burst_cap,
    }
}
