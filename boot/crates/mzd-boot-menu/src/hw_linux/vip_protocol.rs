// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-safe Renesas VIP MCU Commander-only input decoder, illumination tracker, and
//! bounded burst drain built on top of [`mzd_boot_kexec::vip`].

#![forbid(unsafe_code)]

use super::gpio_lvds::{
    compute_lvds_brightness_level, HEC_DIMMER_DEFAULT_PCT, HEC_DIMMER_MAX_PCT,
    LVDS_BRIGHTNESS_WAKE_SAFE,
};
use crate::state::MenuInput;
use std::time::Duration;

pub use mzd_boot_kexec::vip::{
    encode_vip_frame, validate_vip_spi_dev, vip_checksum, VipRxFrame, VipSpiLink, VIP_FRAME_ACK,
    VIP_FRAME_IDLE, VIP_FRAME_LEN, VIP_FRAME_NACK, VIP_IRQ_GPIO, VIP_MSG_HB_REQ, VIP_MSG_HB_RESP,
    VIP_MSG_MAP_NORMAL_MODE, VIP_MSG_MAP_POWERDOWN_READY, VIP_MSG_POWER_HOLD,
    VIP_MSG_SPI_COMM_READY, VIP_MSG_SYS_HELLO, VIP_SPI_DEV, VIP_SPI_MODE, VIP_SPI_SPEED_HZ,
};

/// Ordered `/sys/class/gpio/<name>` aliases for `VIP_IRQ_GPIO` (`gpio42`).
pub const VIP_IRQ_ALIASES: [&str; 3] = ["VIP Interrupt", "SPI Interrupt", "gpio42"];

pub const VIP_MSG_CAN_DAY_MODE: u16 = 0x00e0;
pub const VIP_MSG_HEC_ILLUMINATION_STATUS: u16 = 0x0118;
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

/// Maximum consecutive VIP SPI frames drained per `pump_vip_burst()` call under live-car CAN load.
pub const VIP_PUMP_MAX_BURST: usize = 48;

/// Idle sleep interval (ms) between menu iterations when VIP SPI is idle and no UI redraw ran.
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

/// Pure-safe Renesas VIP SPI Commander-only input decoder wrapping canonical [`VipSpiLink`].
#[derive(Debug, Default)]
pub struct VipMenuLink {
    pub link: VipSpiLink,
    pressed_msg_ids: Vec<u16>,
    logged_unknown_sw: Vec<u16>,
    last_rx_bad_checksum: bool,
    pub back_pressed_seen: bool,
    pub illumination: VipIlluminationState,
    pub last_dimmer_pct: u8,
    pub desired_lvds_brightness: Option<u16>,
    /// Latest calibrated 12 V automotive battery rail reading (`mV`) decoded from VIP `0x0081`.
    pub last_battery_mv: Option<u16>,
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
        self.link.tx_ctrl_kind()
    }

    pub fn enqueue(&mut self, frame: [u8; VIP_FRAME_LEN]) {
        self.link.enqueue_frame(frame);
    }

    pub fn enqueue_startup_handshake(&mut self) {
        self.link.enqueue_startup_handshake();
        self.enqueue_battery_poll();
    }

    /// Queue a single Renesas VIP `0x0080` ATOD battery channel 3 poll frame.
    pub fn enqueue_battery_poll(&mut self) {
        self.enqueue(encode_vip_frame(
            VIP_MSG_ATOD_REQUEST_1,
            &[VIP_ATOD_BATTERY_CHANNEL],
        ));
    }

    /// Minimal early-boot VIP SPI handshake (`0x0002` + `0x0160` `MSG_SPI_COMM_READY` + `0x0030`).
    pub fn enqueue_early_probe_handshake(&mut self) {
        self.enqueue(encode_vip_frame(VIP_MSG_SYS_HELLO, &[]));
        self.enqueue(encode_vip_frame(VIP_MSG_SPI_COMM_READY, &[]));
        self.enqueue_heartbeat();
    }

    pub fn enqueue_heartbeat(&mut self) {
        self.link.enqueue_heartbeat();
    }

    pub fn next_tx_frame(&mut self) -> ([u8; VIP_FRAME_LEN], bool) {
        self.link.next_tx_frame()
    }

    pub fn has_pending_tx(&self) -> bool {
        self.link.has_pending_tx()
    }

    /// Process one 20-byte RX frame, updating heartbeat/ACK state and emitting any decoded
    /// Commander-only [`MenuInput`] events (strictly zero touch events).
    ///
    /// Returns `true` iff the received frame was non-idle.
    pub fn on_rx_frame(
        &mut self,
        raw: &[u8; VIP_FRAME_LEN],
        sent_data: bool,
        out: &mut Vec<MenuInput>,
    ) -> bool {
        let prev_cs = self.link.cs_change;
        let decoded = self.link.on_rx_frame(raw, sent_data);
        self.last_rx_bad_checksum = matches!(decoded, VipRxFrame::BadChecksum);
        if let VipRxFrame::Data { msg_id, len } = decoded {
            let payload = &raw[3..3 + usize::from(len)];
            self.dispatch_vip_msg(msg_id, payload, out);
        }
        if prev_cs == 0 && self.link.cs_change == 1 {
            self.enqueue_battery_poll();
        }
        !matches!(decoded, VipRxFrame::Idle)
    }

    fn dispatch_vip_msg(&mut self, msg_id: u16, payload: &[u8], out: &mut Vec<MenuInput>) {
        match msg_id {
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
            // Verified-on-car Commander switches + ★ Favorites (`0x00a9`, legacy `0x00b6`)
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
    #[inline]
    pub const fn is_busy(self) -> bool {
        self.hit_burst_cap || self.non_idle_rx > 0
    }
}

/// Drain pending Renesas VIP SPI frames in a single bounded burst, immediately transmitting
/// `VIP_FRAME_ACK`/`VIP_FRAME_NACK` in the same burst.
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
        let rx_was_non_idle = if xfer(&tx, &mut rx, link.link.cs_change) {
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
        if transfers >= cap && (link.link.tx_ctrl_kind() == 0 || transfers > cap) {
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
