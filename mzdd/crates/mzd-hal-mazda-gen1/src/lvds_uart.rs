// SPDX-License-Identifier: GPL-3.0-or-later
//! Mazda Connect Gen-1 7" LVDS Display MCU UART Protocol (`/dev/ttymxc0`, 230400 8E1).
//!
//! Byte-exact framing verified against live Mazda silicon:
//! - Cold-wake HDCP-off + AUTO_RESET + NormalMode frames (4-frame idempotent wake sequence)
//! - Brightness PWM frame (`0..=10000` LE): `[0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x02, 0x00, lo, hi, csum]`
//! - Multi-touch poll frame (11 bytes) & checksummed 4-slot decoder emitting zero-alloc
//!   16-byte `mzd_protocol::MzdInputEvent` packets directly!
//!
//! Half-duplex MAX9259/MAX9264 UART1 safety (`bsp/mazda-gen1/patches/0002-imx-uart-honor-cread-rxen-for-half-duplex.patch`):
//! - `CREAD` stays CLEARED (`UCR2_RXEN=0`, `UCR1_RRDYEN=0`) at idle, during `send_cold_wake()`,
//!   during `set_brightness()`, and across `LVDS_TOUCH_POLL_CMD` TX so periodic 49.94 Hz display
//!   reverse-channel sync pulses never trigger the i.MX6 UART1 0xFF-flood soft reset.
//! - `CREAD=1` is enabled strictly for the bounded `4.5 ms` reply window after TX shift finishes,
//!   and immediately cleared back to `CREAD=0` as soon as the reply frame decodes or times out.
//! - On ARMv7 i.MX6Q `/dev/ttymxc0`, optional `/dev/mem` MMIO additionally parks `CSI0_DATA11`
//!   at `ALT5` (`GPIO5_IO29`) outside RX, phase-locks 100 Hz polls into the quiet `[+4.5 ms, +13.0 ms]`
//!   slots between the 49.94 Hz double `262 us` display pulses, and gates RX turnaround on hardware
//!   `UART1_USR2.TXDC == 1`.
//! - `VMIN=1, VTIME=0` ensures Linux `n_tty_poll()` truly blocks until `>= 1` byte arrives instead
//!   of returning spurious `POLLIN` + `read() == 0`.

#[cfg(target_os = "linux")]
mod linux_mmio;
#[cfg(target_os = "linux")]
mod linux_uart;
#[cfg(test)]
mod tests;

#[cfg(target_os = "linux")]
pub mod linux {
    pub use super::linux_mmio::read_touch_frame_polled;
    pub use super::linux_uart::LvdsUart;
}

use mzd_protocol::{InputPhase, MzdInputEvent};
use mzdd_core::backlight::LVDS_BRIGHTNESS_MAX;
use std::time::Duration;

pub const LVDS_UART_DEV: &str = "/dev/ttymxc0";
pub const LVDS_INT_GPIO: u32 = 165; // GPIO6_IO05 (DI_LVDS_INT)
pub const LVDS_POLL_DEADLINE: Duration = Duration::from_micros(4_500);
/// Failsafe lift release timeout (ms) when UART polls drop/time out while any touch slot is held.
pub const LVDS_TOUCH_FAILSAFE_RELEASE_MS: u32 = 250;

pub const LVDS_SER_HDCP_OFF_CMD: [u8; 5] = [0x79, 0x80, 0x95, 0x01, 0x00];
pub const LVDS_DESER_HDCP_OFF_CMD: [u8; 5] = [0x79, 0x90, 0x95, 0x01, 0x00];
pub const LVDS_DESER_AUTO_RESET_CMD: [u8; 5] = [0x79, 0x90, 0x06, 0x01, 0x4f];
/// Stock-matched 7" Display MCU sleep mode frame (`LVDS_SendSleepMode`, mode 6, backlight OFF).
/// Checksum: `sum(0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00) == 0x87`.
pub const LVDS_SLEEP_MODE_CMD: [u8; 11] = [
    0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x87,
];
pub const LVDS_NORMAL_MODE_CMD: [u8; 11] = [
    0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x01, 0x02, 0x00, 0x00, 0x88,
];
pub const LVDS_COLD_WAKE_FRAMES: [&[u8]; 4] = [
    &LVDS_SER_HDCP_OFF_CMD,
    &LVDS_DESER_HDCP_OFF_CMD,
    &LVDS_DESER_AUTO_RESET_CMD,
    &LVDS_NORMAL_MODE_CMD,
];
pub const LVDS_TOUCH_POLL_CMD: [u8; 11] = [
    0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x03, 0x00, 0x00, 0x00, 0x88,
];

/// Compute any remaining cold-boot settle delay (ms) so MAX9264/MAX9268 link-lock has at least
/// `150 ms` of kernel uptime after `reg_lvds_ser` (`gpio-148 = 1`) before UART1 wake frames are
/// transmitted. Returns `0` on any boot already past `150 ms`.
pub fn cold_link_settle_delay_ms(proc_uptime: &str) -> u64 {
    let Some(secs) = proc_uptime
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<f64>().ok())
    else {
        return 0;
    };
    if !secs.is_finite() || secs < 0.0 {
        return 0;
    }
    let elapsed_ms = (secs * 1000.0) as u64;
    150u64.saturating_sub(elapsed_ms)
}

/// Build the exact 11-byte Mazda LVDS backlight brightness frame (`0..=10000`).
pub fn encode_brightness_cmd(level: u16) -> [u8; 11] {
    let clamped = level.min(LVDS_BRIGHTNESS_MAX);
    let [lo, hi] = clamped.to_le_bytes();
    let csum = 0x87u8.wrapping_add(lo).wrapping_add(hi);
    [0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x02, 0x00, lo, hi, csum]
}

/// Zero-allocation stack batch of up to 4 simultaneous multi-touch events from one LVDS poll.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TouchFrameBatch {
    pub len: usize,
    pub events: [MzdInputEvent; 4],
}

impl TouchFrameBatch {
    #[inline]
    pub fn as_slice(&self) -> &[MzdInputEvent] {
        &self.events[..self.len]
    }
}

/// Zero-allocation stack batch of normalized touch transitions (`Down`/`Move`/`Up`) emitted by
/// [`LvdsTouchTracker`] for one LVDS poll cycle (up to 4 active contacts + 4 synthesized lifts).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TouchTransitionBatch {
    pub len: usize,
    pub events: [MzdInputEvent; 8],
}

impl TouchTransitionBatch {
    #[inline]
    pub fn as_slice(&self) -> &[MzdInputEvent] {
        &self.events[..self.len]
    }

    #[inline]
    fn push(&mut self, ev: MzdInputEvent) {
        if self.len < self.events.len() {
            self.events[self.len] = ev;
            self.len += 1;
        }
    }
}

/// Zero-allocation 4-slot stateful LVDS touch lift tracker.
///
/// On Mazda Connect Gen-1 hardware, lifting a finger causes the 7" Display MCU to return a valid
/// checksummed frame with zero active contacts (`raw_id < 2` -> `TouchFrameBatch { len: 0 }`)
/// rather than an explicit `state == 0x20` lift record. `LvdsTouchTracker` tracks all 4 slots so:
/// - Every valid `Some(batch)` (including `batch.len == 0`) synthesizes `InputPhase::Up` for any
///   previously active slot absent from the frame (zero frozen drags / zero blocked Commander focus).
/// - Active contacts are normalized strictly to `InputPhase::Down` on first appearance and
///   `InputPhase::Move` while held; explicit `Up`/`Cancel` emits at most one `Up` (zero duplicates).
/// - If UART polls return `None` for `>= 250 ms` while any slot is held, `poll_timeout_release()`
///   synthesizes `InputPhase::Up` for all held slots so a dropped poll at lift can never glue a
///   finger down permanently.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LvdsTouchTracker {
    active: [Option<(i16, i16)>; 4],
    last_valid_ms: Option<u32>,
}

impl LvdsTouchTracker {
    pub const fn new() -> Self {
        Self {
            active: [None; 4],
            last_valid_ms: None,
        }
    }

    #[inline]
    pub fn any_active(&self) -> bool {
        self.active.iter().any(Option::is_some)
    }

    /// Process a valid decoded `TouchFrameBatch` (MUST be called for `batch.len == 0` too!).
    #[must_use = "forward synthesized touch transitions to input reactor"]
    pub fn process_frame(
        &mut self,
        batch: &TouchFrameBatch,
        ts_ms: u32,
        seq_counter: &mut u32,
    ) -> TouchTransitionBatch {
        self.last_valid_ms = Some(ts_ms);
        let mut seen = [false; 4];
        let mut out = TouchTransitionBatch::default();

        for &ev in batch.as_slice() {
            let slot = ev.code as usize;
            if slot >= self.active.len() {
                continue;
            }
            seen[slot] = true;
            if ev.phase == InputPhase::Up as u8 || ev.phase == InputPhase::Cancel as u8 {
                if self.active[slot].take().is_some() {
                    *seq_counter = seq_counter.wrapping_add(1);
                    out.push(MzdInputEvent::touch(
                        ts_ms,
                        slot as u8,
                        InputPhase::Up,
                        ev.x,
                        ev.y,
                        *seq_counter,
                    ));
                }
            } else {
                let phase = if self.active[slot].is_some() {
                    InputPhase::Move
                } else {
                    InputPhase::Down
                };
                self.active[slot] = Some((ev.x, ev.y));
                *seq_counter = seq_counter.wrapping_add(1);
                out.push(MzdInputEvent::touch(
                    ts_ms,
                    slot as u8,
                    phase,
                    ev.x,
                    ev.y,
                    *seq_counter,
                ));
            }
        }

        for slot in 0..self.active.len() {
            if !seen[slot] {
                if let Some((lx, ly)) = self.active[slot].take() {
                    *seq_counter = seq_counter.wrapping_add(1);
                    out.push(MzdInputEvent::touch(
                        ts_ms,
                        slot as u8,
                        InputPhase::Up,
                        lx,
                        ly,
                        *seq_counter,
                    ));
                }
            }
        }

        out
    }

    /// Failsafe lift release when `poll_touch_frame()` returns `None` for `>= 250 ms` since the
    /// last valid frame while any slot is still held.
    #[must_use = "forward stale-contact release events to input reactor"]
    pub fn poll_timeout_release(
        &mut self,
        now_ms: u32,
        seq_counter: &mut u32,
    ) -> TouchTransitionBatch {
        let mut out = TouchTransitionBatch::default();
        if !self.any_active() {
            return out;
        }
        let Some(last_ms) = self.last_valid_ms else {
            return out;
        };
        if now_ms.wrapping_sub(last_ms) < LVDS_TOUCH_FAILSAFE_RELEASE_MS {
            return out;
        }
        for slot in 0..self.active.len() {
            if let Some((lx, ly)) = self.active[slot].take() {
                *seq_counter = seq_counter.wrapping_add(1);
                out.push(MzdInputEvent::touch(
                    now_ms,
                    slot as u8,
                    InputPhase::Up,
                    lx,
                    ly,
                    *seq_counter,
                ));
            }
        }
        out
    }
}

/// Decode a validated Mazda LVDS touch response frame into a zero-allocation `TouchFrameBatch`.
/// Returns `None` if no valid checksummed `[0x79, 0x02, 0x00, len, 0x03, ..., csum]` frame exists.
pub fn decode_touch_frame(
    raw: &[u8],
    ts_ms: u32,
    seq_counter: &mut u32,
) -> Option<TouchFrameBatch> {
    let pos = raw
        .windows(3)
        .position(|w| w[0] == 0x79 && w[1] == 0x02 && w[2] == 0x00)?;
    let pkt = &raw[pos..];
    if pkt.len() < 13 || pkt[4] != 0x03 {
        return None;
    }
    let body_len = pkt[3] as usize;
    if body_len < 8 || pkt.len() < 4 + body_len + 1 {
        return None;
    }
    let csum_idx = 4 + body_len;
    let calc = pkt[..csum_idx]
        .iter()
        .fold(0u8, |acc, &b| acc.wrapping_add(b));
    if pkt[csum_idx] != calc {
        return None;
    }

    let count = ((body_len - 1) / 7).min(4);
    let mut batch = TouchFrameBatch::default();
    for i in 0..count {
        let rec = &pkt[5 + i * 7..5 + (i + 1) * 7];
        let raw_id = rec[0];
        if raw_id < 2 {
            continue;
        }
        let slot = (raw_id - 2).min(3);
        let state = rec[1];
        let phase = if state == 0x20 {
            InputPhase::Up
        } else if state == 0x01 || state == 0x00 {
            InputPhase::Down
        } else {
            InputPhase::Move
        };
        let x = ((((rec[2] as u16) << 2) | ((rec[4] as u16) >> 6)).min(799)) as i16;
        let y_inv = (((rec[3] as u16) << 2) | (((rec[4] as u16) >> 2) & 0x03)).min(479);
        let y = (479u16.saturating_sub(y_inv)) as i16;
        *seq_counter = seq_counter.wrapping_add(1);
        batch.events[batch.len] = MzdInputEvent::touch(ts_ms, slot, phase, x, y, *seq_counter);
        batch.len += 1;
    }
    Some(batch)
}
