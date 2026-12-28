// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux `/dev/ttymxc0` 230400 8E1 half-duplex Display MCU UART transport (`LvdsUart`).

use super::linux_mmio::{read_touch_frame_polled, LvdsMmio};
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

const DEFAULT_DISPLAY_PERIOD_US: u64 = 20_025;
const SLOT_A_OFFSET_US: u64 = 4_500;
const SLOT_B_OFFSET_US: u64 = 13_000;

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
    pulse_anchor: Option<Instant>,
    pulse_period_us: u64,
    next_slot: PollSlot,
    resync_countdown: u32,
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
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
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
            pulse_period_us: DEFAULT_DISPLAY_PERIOD_US,
            next_slot: PollSlot::SlotA,
            resync_countdown: 25,
            active_touch: false,
            transport,
            last_slot: Instant::now(),
            tcsetattr_err_logged: false,
        };
        if this.mmio.has_gpio5() {
            let _ = this.detect_display_pulse(Duration::from_millis(24));
        }
        Ok(this)
    }

    #[inline]
    fn set_rx_enable(&mut self, enabled: bool) {
        let tio = if enabled {
            &self.tio_rx_on
        } else {
            &self.tio_rx_off
        };
        let rc = unsafe { libc::tcsetattr(self.file.as_raw_fd(), libc::TCSANOW, tio) };
        if rc != 0 && !self.tcsetattr_err_logged {
            self.tcsetattr_err_logged = true;
            eprintln!(
                "mzd-lvds: WARNING: tcsetattr(CREAD={}) failed: {}",
                u8::from(enabled),
                std::io::Error::last_os_error()
            );
        }
        self.rx_enabled = enabled;
    }

    #[cfg(test)]
    pub(crate) fn debug_termios_and_state(&self) -> (libc::termios, libc::termios, bool) {
        (self.tio_rx_off, self.tio_rx_on, self.rx_enabled)
    }

    /// Observe `GPIO5_IO29` (while `MUX=5` & `CREAD=0`) for the Mazda display's periodic
    /// `~262 us` LOW reverse-channel pulse (`49.94 Hz` / `20.025 ms`), locking our touch
    /// polling phase cleanly outside the `1.7 ms` noisy pulse window.
    fn detect_display_pulse(&mut self, timeout: Duration) -> bool {
        if !self.mmio.has_gpio5() {
            return false;
        }
        self.set_rx_enable(false);
        self.mmio.set_rx_mux(5);
        let deadline = Instant::now() + timeout;
        let mut low_start: Option<Instant> = None;
        while Instant::now() < deadline {
            let high = self.mmio.read_rx_pin();
            let now = Instant::now();
            if !high {
                low_start.get_or_insert(now);
            } else if let Some(ls) = low_start.take() {
                let dur_us = now.saturating_duration_since(ls).as_micros();
                if dur_us >= 150 {
                    if let Some(prev) = self.pulse_anchor {
                        let elapsed_us = ls.saturating_duration_since(prev).as_micros() as u64;
                        if elapsed_us >= 18_000 {
                            let cycles =
                                (elapsed_us + self.pulse_period_us / 2) / self.pulse_period_us;
                            if cycles >= 1 {
                                let est = elapsed_us / cycles;
                                if (19_800..=20_250).contains(&est) {
                                    self.pulse_period_us = (self.pulse_period_us * 3 + est) / 4;
                                }
                            }
                        }
                    }
                    self.pulse_anchor = Some(ls);
                    self.next_slot = PollSlot::SlotA;
                    self.resync_countdown = 25;
                    return true;
                }
            }
            thread::sleep(Duration::from_micros(30));
        }
        false
    }

    pub fn enable_realtime_priority(&self) {
        unsafe {
            let mut param: libc::sched_param = std::mem::zeroed();
            param.sched_priority = 20;
            let _ = libc::sched_setscheduler(0, libc::SCHED_FIFO, &param);
        }
    }

    /// Pace polls cleanly to 100 Hz (`10.012 ms` half-cycle of the `49.94 Hz` LVDS frame).
    /// When GPIO5 MMIO is available on Mazda Gen-1 silicon, phase-locks strictly into the
    /// quiet `[+4.5 ms, +13.0 ms]` slots between the display's 49.94 Hz sync pulses.
    pub fn wait_next_poll_slot(&mut self) {
        if !self.mmio.has_gpio5() {
            let target = Duration::from_micros(10_012);
            let elapsed = self.last_slot.elapsed();
            if elapsed < target {
                thread::sleep(target - elapsed);
            }
            self.last_slot = Instant::now();
            return;
        }

        let period = Duration::from_micros(self.pulse_period_us);
        let Some(mut anchor) = self.pulse_anchor else {
            thread::sleep(Duration::from_micros(if self.active_touch {
                8_333
            } else {
                10_000
            }));
            if !self.active_touch {
                let _ = self.detect_display_pulse(Duration::from_millis(22));
            }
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
            if !self.active_touch {
                if self.resync_countdown == 0 {
                    let watch_at = anchor
                        .checked_sub(Duration::from_micros(700))
                        .unwrap_or(now);
                    if let Some(rem) = watch_at.checked_duration_since(Instant::now()) {
                        thread::sleep(rem);
                    }
                    if self.detect_display_pulse(Duration::from_micros(3_500)) {
                        anchor = self.pulse_anchor.unwrap_or(anchor);
                    } else {
                        self.resync_countdown = 25;
                    }
                } else {
                    self.resync_countdown -= 1;
                }
            }
            slot_a = anchor + Duration::from_micros(SLOT_A_OFFSET_US);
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

    /// Poll multi-touch coordinates with half-duplex `CREAD` RX gating:
    /// - Keeps `CREAD=0` (`UCR2_RXEN=0`) during TX shift (`525 us` @ 230400 8E1)
    /// - Enables `CREAD=1` + `tcflush(TCIFLUSH)` strictly for the bounded `4.5 ms` reply window
    /// - Immediately clears `CREAD=0` (`UCR2_RXEN=0`) -> parks `ALT5` when done.
    pub fn poll_touch_frame(
        &mut self,
        ts_ms: u32,
        seq_counter: &mut u32,
    ) -> Option<TouchFrameBatch> {
        let fd = self.file.as_raw_fd();
        self.set_rx_enable(false);
        self.mmio.set_rx_mux(5);
        if !self.mmio.read_rx_pin() {
            return None;
        }
        let tx_start = Instant::now();
        if self.file.write_all(&LVDS_TOUCH_POLL_CMD).is_err() {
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

        let (batch, _) = read_touch_frame_polled(fd, ts_ms, seq_counter, LVDS_POLL_DEADLINE);

        // Disable UCR2_RXEN (`CREAD=0`) FIRST so parking CSI0_DAT11 at ALT5 never glitches RXD!
        self.set_rx_enable(false);
        self.mmio.set_rx_mux(5);

        self.active_touch = batch
            .as_ref()
            .is_some_and(|b| b.as_slice().iter().any(|e| e.phase != InputPhase::Up as u8));
        batch
    }
}
