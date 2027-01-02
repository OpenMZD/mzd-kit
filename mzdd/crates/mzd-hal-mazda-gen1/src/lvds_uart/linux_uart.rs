// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux `/dev/ttymxc0` 230400 8E1 half-duplex Display MCU UART transport (`LvdsUart`).

mod sync;

use super::linux_mmio::{read_touch_reply, LvdsMmio, PollStats};
use super::{
    cold_link_settle_delay_ms, encode_brightness_cmd, TouchFrameBatch, LVDS_COLD_WAKE_FRAMES,
    LVDS_DESER_HDCP_OFF_CMD, LVDS_POLL_DEADLINE, LVDS_SER_HDCP_OFF_CMD, LVDS_SLEEP_MODE_CMD,
    LVDS_TOUCH_POLL_CMD, LVDS_UART_DEV,
};
use mzd_protocol::InputPhase;
use mzdd_core::HalError;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::thread;
use std::time::{Duration, Instant};

use sync::DEFAULT_DISPLAY_PERIOD_US;
#[cfg(test)]
pub(super) use sync::{
    recovery_period_us, UnanchoredSyncBackoff, UNANCHORED_ACTIVE_PERIOD_US,
    UNANCHORED_BACKOFF_SCHEDULE_MS, UNANCHORED_IDLE_PERIOD_US,
};
#[cfg(not(test))]
use sync::{
    recovery_period_us, UnanchoredSyncBackoff, UNANCHORED_ACTIVE_PERIOD_US,
    UNANCHORED_IDLE_PERIOD_US,
};
pub(super) use sync::{PulseEdgeDetector, PULSE1_MIN_HIGH_US};

const SLOT_A_OFFSET_US: u64 = 4_500;
const SLOT_B_OFFSET_US: u64 = 13_000;
const RESYNC_COUNTDOWN: u32 = 25;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PollSlot {
    SlotA,
    SlotB,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UartTransport {
    Hardware,
    Virtual,
}

/// Linux `/dev/ttymxc0` 230400 8E1 Display MCU transport (100 Hz half-duplex touch + brightness PWM).
pub struct LvdsUart {
    file: File,
    tio_rx_off: libc::termios,
    tio_rx_on: libc::termios,
    rx_enabled: bool,
    mmio: LvdsMmio,
    // The scheduler advances pulse_anchor even when it did not see an edge.
    pulse_anchor: Option<Instant>,
    last_measured_pulse: Option<Instant>,
    pulse_period_us: u64,
    next_slot: PollSlot,
    resync_countdown: u32,
    missed_windows: u32,
    unanchored_backoff: UnanchoredSyncBackoff,
    stats: PollStats,
    active_touch: bool,
    transport: UartTransport,
    last_slot: Instant,
    tcsetattr_err_logged: bool,
}

impl LvdsUart {
    pub fn open(dev: &str) -> Result<Self, HalError> {
        let transport = if dev == LVDS_UART_DEV {
            UartTransport::Hardware
        } else {
            UartTransport::Virtual
        };
        let mmio = match transport {
            UartTransport::Hardware => LvdsMmio::open_arm(),
            UartTransport::Virtual => LvdsMmio::empty(),
        };
        mmio.init_idle_rx_pad();

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC)
            .open(dev)?;
        let fd = file.as_raw_fd();
        // Pre-build RX-off (`CREAD=0` -> `UCR2_RXEN=0` via kernel patch 0002) and RX-on
        // (`CREAD=1` -> `UCR2_RXEN=1`) termios structs, both with `VMIN=1, VTIME=0` so
        // Linux `n_tty_poll()` truly blocks until >= 1 byte arrives.
        let mut tio_rx_on: libc::termios = unsafe { std::mem::zeroed() };
        let tio_rx_off: libc::termios;
        unsafe {
            if libc::tcgetattr(fd, &mut tio_rx_on) != 0 {
                return Err(HalError::Io(std::io::Error::last_os_error()));
            }
            libc::cfmakeraw(&mut tio_rx_on);
            tio_rx_on.c_iflag |= libc::IGNBRK | libc::IGNPAR;
            tio_rx_on.c_cflag |= libc::CS8 | libc::PARENB | libc::CLOCAL | libc::CREAD;
            tio_rx_on.c_cflag &= !(libc::PARODD | libc::CSTOPB | libc::CRTSCTS);
            libc::cfsetispeed(&mut tio_rx_on, libc::B230400);
            libc::cfsetospeed(&mut tio_rx_on, libc::B230400);
            tio_rx_on.c_cc[libc::VMIN] = 1;
            tio_rx_on.c_cc[libc::VTIME] = 0;

            tio_rx_off = libc::termios {
                c_cflag: tio_rx_on.c_cflag & !libc::CREAD,
                ..tio_rx_on
            };
            if libc::tcsetattr(fd, libc::TCSANOW, &tio_rx_off) != 0 {
                return Err(HalError::Io(std::io::Error::last_os_error()));
            }
            libc::tcflush(fd, libc::TCIOFLUSH);
        }
        let mut this = Self {
            file,
            tio_rx_off,
            tio_rx_on,
            rx_enabled: false,
            mmio,
            pulse_anchor: None,
            last_measured_pulse: None,
            pulse_period_us: DEFAULT_DISPLAY_PERIOD_US,
            next_slot: PollSlot::SlotA,
            resync_countdown: RESYNC_COUNTDOWN,
            missed_windows: 0,
            unanchored_backoff: UnanchoredSyncBackoff::new(),
            stats: PollStats::default(),
            active_touch: false,
            transport,
            last_slot: Instant::now(),
            tcsetattr_err_logged: false,
        };
        if this.mmio.has_gpio5()
            && !this.detect_display_pulse(Duration::from_millis(24), PULSE1_MIN_HIGH_US)
        {
            let now = Instant::now();
            this.unanchored_backoff.on_probe_failed(now);
            this.last_slot = now;
        }
        Ok(this)
    }

    #[inline]
    fn set_rx_enable(&mut self, enabled: bool) {
        if self.rx_enabled == enabled {
            return;
        }
        let tio = if enabled {
            &self.tio_rx_on
        } else {
            &self.tio_rx_off
        };
        let rc = unsafe { libc::tcsetattr(self.file.as_raw_fd(), libc::TCSANOW, tio) };
        if rc == 0 {
            self.rx_enabled = enabled;
        } else if !self.tcsetattr_err_logged {
            self.tcsetattr_err_logged = true;
            eprintln!(
                "mzd-lvds: WARNING: tcsetattr(CREAD={}) failed: {}",
                u8::from(enabled),
                std::io::Error::last_os_error()
            );
        }
    }

    #[cfg(test)]
    pub(crate) fn debug_termios_and_state(&self) -> (libc::termios, libc::termios, bool) {
        (self.tio_rx_off, self.tio_rx_on, self.rx_enabled)
    }

    #[cfg(test)]
    pub(super) fn debug_unanchored_backoff_mut(&mut self) -> &mut UnanchoredSyncBackoff {
        &mut self.unanchored_backoff
    }

    /// Observe `GPIO5_IO29` (while `MUX=5` & `CREAD=0`) for the Mazda display's periodic
    /// `~262 us` LOW reverse-channel pulse (nominally `49.94 Hz` / `20.025 ms`), locking our touch
    /// polling phase cleanly outside the `1.7 ms` noisy pulse window.
    ///
    /// Always requires a real HIGH->LOW falling edge (never timestamps an in-progress LOW).
    /// On full-period scans (`min_high_us = PULSE1_MIN_HIGH_US`), requires `>= 2 ms` of continuous
    /// HIGH lead-in so pulse 2 of a `~1.4 ms`-spaced doublet cannot alias pulse 1.
    fn detect_display_pulse(&mut self, timeout: Duration, min_high_us: u64) -> bool {
        if !self.mmio.has_gpio5() {
            return false;
        }
        self.set_rx_enable(false);
        self.mmio.set_rx_mux(5);
        let deadline = Instant::now() + timeout;
        let mut detector = PulseEdgeDetector::new(min_high_us);
        while Instant::now() < deadline {
            let high = self.mmio.read_rx_pin();
            let now = Instant::now();
            if let Some(ls) = detector.step(high, now) {
                // Keep the existing cadence while phase lock is healthy.
                // A prediction made just before this edge cannot measure its period.
                if self.missed_windows >= 2 {
                    if let Some(prev) = self.last_measured_pulse {
                        self.pulse_period_us = recovery_period_us(
                            ls.saturating_duration_since(prev).as_micros() as u64,
                            self.pulse_period_us,
                        );
                    }
                }
                self.last_measured_pulse = Some(ls);
                self.stats.sync_hits = self.stats.sync_hits.saturating_add(1);
                self.missed_windows = 0;
                self.pulse_anchor = Some(ls);
                self.next_slot = PollSlot::SlotA;
                self.resync_countdown = RESYNC_COUNTDOWN;
                self.unanchored_backoff.on_anchored();
                return true;
            }
            thread::sleep(Duration::from_micros(30));
        }
        self.stats.sync_misses = self.stats.sync_misses.saturating_add(1);
        false
    }

    pub fn enable_realtime_priority(&self) {
        unsafe {
            let mut param: libc::sched_param = std::mem::zeroed();
            param.sched_priority = 20;
            if libc::sched_setscheduler(0, libc::SCHED_FIFO, &param) != 0 {
                eprintln!(
                    "mzd-lvds: WARNING: sched_setscheduler(SCHED_FIFO, 20) failed: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
    }

    /// Attempt normal or full-period recovery resync when idle at a display frame boundary.
    /// Returns `Some(anchor)` to continue to Slot A, or `None` when full recovery failed and
    /// cold acquisition should run on the next cycle.
    fn resync_idle_pulse(&mut self, anchor: Instant, now: Instant) -> Option<Instant> {
        if self.active_touch {
            return Some(anchor);
        }
        if self.resync_countdown > 0 {
            self.resync_countdown -= 1;
            return Some(anchor);
        }
        // Retry a miss on the next idle cycle. After two misses, search a full period
        // (requiring quiet lead-in for pulse 1) instead of free-running out of phase.
        let recovering = self.missed_windows >= 2;
        let early_us = if recovering { 3_000 } else { 700 };
        let timeout_us = if recovering { 24_000 } else { 3_500 };
        let min_high_us = if recovering { PULSE1_MIN_HIGH_US } else { 0 };
        let watch_at = anchor
            .checked_sub(Duration::from_micros(early_us))
            .unwrap_or(now);
        if let Some(rem) = watch_at.checked_duration_since(Instant::now()) {
            thread::sleep(rem);
        }
        if self.detect_display_pulse(Duration::from_micros(timeout_us), min_high_us) {
            Some(self.pulse_anchor.unwrap_or(anchor))
        } else if recovering {
            // No trustworthy edge. Drop the stale phase and enter 100 Hz free-run with escalating
            // periodic sync probes (the 24 ms recovery scan just ran above).
            let now = Instant::now();
            self.pulse_anchor = None;
            self.last_measured_pulse = None;
            self.pulse_period_us = DEFAULT_DISPLAY_PERIOD_US;
            self.missed_windows = 0;
            self.unanchored_backoff.on_probe_failed(now);
            self.last_slot = now;
            None
        } else {
            self.missed_windows = self.missed_windows.saturating_add(1);
            Some(anchor)
        }
    }

    fn pace_free_run_slot(&mut self, target: Duration) {
        let elapsed = self.last_slot.elapsed();
        if elapsed < target {
            thread::sleep(target - elapsed);
        }
        self.last_slot = Instant::now();
    }

    /// Pace polls at two per display cycle (nominally 100 Hz).
    /// When GPIO5 MMIO is available on Mazda Gen-1 silicon, phase-locks strictly into the
    /// quiet `[+4.5 ms, +13.0 ms]` slots between the display's sync pulses, or free-runs cleanly
    /// at `100 Hz` (`10_012 us`) with escalating periodic sync probes (`1 s -> 2 s -> 5 s`) when
    /// the display stops emitting reverse-channel sync pulses.
    pub fn wait_next_poll_slot(&mut self) {
        if !self.mmio.has_gpio5() {
            self.pace_free_run_slot(Duration::from_micros(UNANCHORED_IDLE_PERIOD_US));
            return;
        }

        if self.pulse_anchor.is_none() {
            let target = Duration::from_micros(if self.active_touch {
                UNANCHORED_ACTIVE_PERIOD_US
            } else {
                UNANCHORED_IDLE_PERIOD_US
            });
            self.pace_free_run_slot(target);
            if self.active_touch || !self.unanchored_backoff.should_probe(self.last_slot) {
                return;
            }
            if !self.detect_display_pulse(Duration::from_millis(24), PULSE1_MIN_HIGH_US) {
                let now = Instant::now();
                self.unanchored_backoff.on_probe_failed(now);
                self.last_slot = now;
                return;
            }
            // Rejoin at Slot A, never poll immediately after the first low pulse
            // of a doublet while the second pulse may still be pending.
        }
        let period = Duration::from_micros(self.pulse_period_us);
        let Some(mut anchor) = self.pulse_anchor else {
            return;
        };

        let now = Instant::now();
        while anchor + period <= now {
            anchor += period;
        }
        self.pulse_anchor = Some(anchor);

        if self.next_slot == PollSlot::SlotB {
            self.next_slot = PollSlot::SlotA;
            let target = anchor + Duration::from_micros(SLOT_B_OFFSET_US);
            if let Some(rem) = target.checked_duration_since(now) {
                thread::sleep(rem);
            }
            return;
        }

        let mut slot_a = anchor + Duration::from_micros(SLOT_A_OFFSET_US);
        if slot_a <= now {
            anchor += period;
            self.pulse_anchor = Some(anchor);
            let Some(synced_anchor) = self.resync_idle_pulse(anchor, now) else {
                return;
            };
            slot_a = synced_anchor + Duration::from_micros(SLOT_A_OFFSET_US);
        }
        self.next_slot = PollSlot::SlotB;
        if let Some(rem) = slot_a.checked_duration_since(Instant::now()) {
            thread::sleep(rem);
        }
    }

    /// Transmit a single half-duplex UART1 frame while `CREAD=0` (`UCR2_RXEN=0`) and
    /// `CSI0_DAT11` is parked at `ALT5`, guarding against active display sync pulses.
    fn write_guarded_frame(&mut self, frame: &[u8]) -> Result<(), HalError> {
        let fd = self.file.as_raw_fd();
        self.set_rx_enable(false);
        self.mmio.set_rx_mux(5);
        let bus_wait = Instant::now();
        while !self.mmio.read_rx_pin() && bus_wait.elapsed() < Duration::from_millis(4) {
            thread::sleep(Duration::from_micros(100));
        }
        let tx_start = Instant::now();
        self.file.write_all(frame)?;
        if self.mmio.has_uart1() {
            let wire_yield_us = (frame.len() as u64).saturating_mul(41).max(160);
            thread::sleep(Duration::from_micros(wire_yield_us));
            let bound_us = wire_yield_us.saturating_add(1_100);
            while !self.mmio.tx_complete() && tx_start.elapsed() < Duration::from_micros(bound_us) {
                std::hint::spin_loop();
            }
        } else {
            unsafe {
                let _ = libc::tcdrain(fd);
            }
        }
        unsafe {
            libc::tcflush(fd, libc::TCIFLUSH);
        }
        Ok(())
    }

    /// Disarm any lingering MAX9259/MAX9268 HDCP state (e.g. after a warm Stock
    /// `Nav+Back+Mute` reset) and hold the Display MCU dark (`PWM=0` + `SleepMode` mode 6)
    /// strictly with `CREAD=0` before `drmModeSetCrtc()` reveal.
    pub fn disarm_hdcp_dark(&mut self) {
        for (idx, frame) in [&LVDS_SER_HDCP_OFF_CMD[..], &LVDS_DESER_HDCP_OFF_CMD[..]]
            .iter()
            .enumerate()
        {
            if let Err(e) = self.write_guarded_frame(frame) {
                eprintln!("mzd-lvds: early HDCP-off frame #{idx} write failed: {e}");
            }
            thread::sleep(Duration::from_millis(4));
        }
        if let Err(e) = self.send_sleep_mode() {
            eprintln!("mzd-lvds: early disarm_hdcp_dark sleep failed: {e}");
        }
    }

    pub fn send_cold_wake(&mut self) {
        if self.transport == UartTransport::Hardware {
            if let Ok(uptime) = std::fs::read_to_string("/proc/uptime") {
                let wait_ms = cold_link_settle_delay_ms(&uptime);
                if wait_ms > 0 {
                    thread::sleep(Duration::from_millis(wait_ms));
                }
            }
        }
        for (idx, frame) in LVDS_COLD_WAKE_FRAMES.iter().enumerate() {
            // Before asserting `LVDS_NORMAL_MODE_CMD` (idx == 3), explicitly zero backlight
            // PWM so warm restarts from Stock Mazda Connect never flash stale Stock brightness!
            if idx + 1 == LVDS_COLD_WAKE_FRAMES.len() {
                if let Err(e) = self.set_brightness(0) {
                    eprintln!("mzd-lvds: cold-wake pre-normal PWM=0 failed: {e}");
                }
                thread::sleep(Duration::from_millis(4));
            }
            if let Err(e) = self.write_guarded_frame(frame) {
                eprintln!("mzd-lvds: cold-wake frame #{idx} write failed: {e}");
            }
            let settle_ms = if idx + 1 < LVDS_COLD_WAKE_FRAMES.len() {
                8
            } else {
                12
            };
            thread::sleep(Duration::from_millis(settle_ms));
        }
        // Display link just woke/reset: arm an immediate sync-pulse re-probe on the next idle slot.
        self.unanchored_backoff.reset_immediate();
        self.last_slot = Instant::now();
    }

    pub fn set_brightness(&mut self, level: u16) -> Result<(), HalError> {
        let cmd = encode_brightness_cmd(level);
        self.write_guarded_frame(&cmd)
    }

    /// Put the Mazda 7" Display MCU into Stock-matched sleep mode (backlight `0` + `8 ms`
    /// settle + [`LVDS_SLEEP_MODE_CMD`] mode 6 + `8 ms` settle) with `CREAD=0` (`UCR2_RXEN=0`)
    /// during stealth-dark Door-Open Pre-Wake and before clean hardware reboots.
    pub fn send_sleep_mode(&mut self) -> Result<(), HalError> {
        self.set_brightness(0)?;
        thread::sleep(Duration::from_millis(8));
        self.write_guarded_frame(&LVDS_SLEEP_MODE_CMD)?;
        thread::sleep(Duration::from_millis(8));
        Ok(())
    }

    // Emit one aggregate outside the RX/turnaround window, never per packet.
    fn report_poll_stats(&mut self, ts_ms: u32) {
        if self.transport != UartTransport::Hardware {
            return;
        }
        let s = &mut self.stats;
        let since_ms = *s.since_ms.get_or_insert(ts_ms);
        if ts_ms.wrapping_sub(since_ms) >= 30_000 {
            eprintln!(
                "mzd-lvds: gpio={} anchored={} period_us={} sync_hits={} sync_misses={} \
                 valid={} timeouts={} invalid={} bus_busy={} tx_errors={}",
                self.mmio.has_gpio5(),
                self.pulse_anchor.is_some(),
                self.pulse_period_us,
                s.sync_hits,
                s.sync_misses,
                s.valid,
                s.timeouts,
                s.invalid,
                s.bus_busy,
                s.tx_errors,
            );
            *s = PollStats {
                since_ms: Some(ts_ms),
                ..PollStats::default()
            };
        }
    }

    /// Poll multi-touch coordinates with half-duplex `CREAD` RX gating:
    /// - Keeps `CREAD=0` (`UCR2_RXEN=0`) during TX shift (`525 us` @ 230400 8E1)
    /// - Enables `CREAD=1` + `tcflush(TCIFLUSH)` strictly for the bounded `4.5 ms` reply window
    /// - Immediately clears `CREAD=0` (`UCR2_RXEN=0`) -> parks `ALT5` when done.
    pub fn poll_touch_frame(
        &mut self,
        ts_ms: u32,
        seq_counter: &mut u32,
    ) -> Option<TouchFrameBatch> {
        let prev_valid = self.stats.valid;
        let prev_timeouts = self.stats.timeouts;
        let prev_bus_busy = self.stats.bus_busy;
        let batch = self.exchange_touch_frame(ts_ms, seq_counter);
        if self.pulse_anchor.is_none() {
            if self.stats.bus_busy > prev_bus_busy || self.stats.timeouts > prev_timeouts {
                self.unanchored_backoff.on_link_disturbance();
            } else if self.stats.valid > prev_valid {
                self.unanchored_backoff.on_clean_reply();
            }
        }
        // A skipped poll (line held low) must not leave the scheduler
        // suppressing resync indefinitely after the last contact.
        self.active_touch = batch
            .as_ref()
            .is_some_and(|b| b.as_slice().iter().any(|e| e.phase != InputPhase::Up as u8));
        self.report_poll_stats(ts_ms);
        batch
    }

    fn exchange_touch_frame(
        &mut self,
        ts_ms: u32,
        seq_counter: &mut u32,
    ) -> Option<TouchFrameBatch> {
        let fd = self.file.as_raw_fd();
        self.set_rx_enable(false);
        self.mmio.set_rx_mux(5);
        if !self.mmio.read_rx_pin() {
            self.stats.bus_busy = self.stats.bus_busy.saturating_add(1);
            return None;
        }
        let tx_start = Instant::now();
        if let Err(e) = self.file.write_all(&LVDS_TOUCH_POLL_CMD) {
            if self.stats.tx_errors == 0 {
                eprintln!("mzd-lvds: touch poll write failed: {e}");
            }
            self.stats.tx_errors = self.stats.tx_errors.saturating_add(1);
            return None;
        }

        if self.mmio.has_uart1() {
            // Yield CPU for most of the 525 us 11-byte 230400 8E1 TX shift, then wait for
            // exact hardware UART1_USR2.TXDC == 1 (+ 45 us turnaround settle).
            thread::sleep(Duration::from_micros(440));
            while !self.mmio.tx_complete() && tx_start.elapsed() < Duration::from_micros(1_500) {
                std::hint::spin_loop();
            }
            let settle = Instant::now();
            while settle.elapsed() < Duration::from_micros(45) {
                std::hint::spin_loop();
            }
        } else if self.transport == UartTransport::Hardware {
            // Non-MMIO fallback on real UART1: wait 640 us (525 us wire shift + 115 us margin)
            // instead of jiffy-quantized tcdrain() which can oversleep 10-20 ms past the
            // ~220 us Display MCU turnaround window.
            thread::sleep(Duration::from_micros(440));
            while tx_start.elapsed() < Duration::from_micros(640) {
                std::hint::spin_loop();
            }
        } else {
            // PTY / non-hardware test transport: drain immediately.
            unsafe {
                let _ = libc::tcdrain(fd);
            }
        }

        // Switch pinmux to ALT3 while UART1 RX hardware is OFF, flush stale RX, then enable CREAD=1!
        self.mmio.set_rx_mux(3);
        unsafe {
            libc::tcflush(fd, libc::TCIFLUSH);
        }
        self.set_rx_enable(true);

        let (batch, _) =
            read_touch_reply(fd, ts_ms, seq_counter, LVDS_POLL_DEADLINE, &mut self.stats);

        // Disable UCR2_RXEN (`CREAD=0`) FIRST so parking CSI0_DAT11 at ALT5 never glitches RXD!
        self.set_rx_enable(false);
        self.mmio.set_rx_mux(5);
        batch
    }
}
