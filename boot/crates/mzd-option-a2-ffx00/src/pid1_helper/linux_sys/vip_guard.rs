// SPDX-License-Identifier: GPL-3.0-or-later
//! Background Renesas VIP SPI (`/dev/spidev1.0`) + `DO_WDI` keepalive guard thread built on
//! canonical [`mzd_boot_kexec::vip`].

use super::display_wait::send_lvds_brightness_best_effort;
use crate::pid1_helper::{
    HW_WDI_ALIASES, HW_WDI_DISABLE_ALIASES, HW_WDI_DISABLE_GPIO, HW_WDI_GPIO,
    LVDS_BRIGHTNESS_WAKE_SAFE, VIP_FRAME_LEN, VIP_IRQ_GPIO, VipIlluminationState,
    VipKeepaliveStats, VipLinkMini, set_sysfs_gpio_output,
};
use mzd_boot_kexec::vip::{VIP_IRQ_ALIASES, VipIrqPin, VipSpiDevice, kick_hw_wdi_at};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::time::{Duration, Instant};

const BRIGHTNESS_UNSET: u16 = u16::MAX;

fn init_vip_gpio_pins() -> VipIrqPin {
    // Belt-and-suspenders HW WDI safety: keep DO_WDI_DISABLE (`Watchdog Disable` / gpio87)
    // HIGH and prime DO_WDI (`Watchdog Interrupt` / gpio84) LOW before periodic 400 ms pulses
    // alongside VIP SPI 0x0030 heartbeats.
    if let Err(e) = set_sysfs_gpio_output(HW_WDI_DISABLE_GPIO, &HW_WDI_DISABLE_ALIASES, true) {
        eprintln!("GL_FLASH_HELPER_WDI_DISABLE_WARN: {e}");
    }
    if let Err(e) = set_sysfs_gpio_output(HW_WDI_GPIO, &HW_WDI_ALIASES, false) {
        eprintln!("GL_FLASH_HELPER_WDI_INIT_WARN: {e}");
    }
    VipIrqPin::open_falling_edge_at(Path::new("/sys/class/gpio"), VIP_IRQ_GPIO, &VIP_IRQ_ALIASES)
}

struct VipLoopShared {
    stop: Arc<AtomicBool>,
    ok_presses: Arc<AtomicU32>,
    lvds_live: Arc<AtomicBool>,
    desired_brightness: Arc<AtomicU16>,
    last_sent_brightness: Arc<AtomicU16>,
}

fn sync_live_lvds_brightness(link: &VipLinkMini, shared: &VipLoopShared) {
    let Some(target) = link.illumination.desired_lvds_brightness else {
        return;
    };
    shared.desired_brightness.store(target, Ordering::Release);
    if !shared.lvds_live.load(Ordering::Acquire) {
        return;
    }
    if target != shared.last_sent_brightness.load(Ordering::Acquire)
        && send_lvds_brightness_best_effort(target)
    {
        shared.last_sent_brightness.store(target, Ordering::Release);
    }
}

fn run_vip_keepalive_loop(
    spi: &VipSpiDevice,
    irq_pin: &VipIrqPin,
    initial_illumination: VipIlluminationState,
    shared: &VipLoopShared,
) -> VipKeepaliveStats {
    let sys_gpio = Path::new("/sys/class/gpio");
    let mut link = VipLinkMini::new();
    link.seed_illumination(initial_illumination);
    link.enqueue_startup_handshake();
    let mut last_hb = Instant::now();
    let mut last_wdi: Option<Instant> = None;
    let mut wdi_kicks: u64 = 0;
    let mut initial_pending = irq_pin.is_asserted();
    let mut logged_cs_fallback = false;
    let mut last_ok_seen: u64 = 0;
    let mut rx = [0u8; VIP_FRAME_LEN];

    while !shared.stop.load(Ordering::Acquire) {
        let now = Instant::now();
        let wdi_due = last_wdi
            .is_none_or(|prev| now.saturating_duration_since(prev) >= Duration::from_millis(400));
        if wdi_due {
            if kick_hw_wdi_at(sys_gpio).is_ok() {
                wdi_kicks = wdi_kicks.saturating_add(1);
            }
            last_wdi = Some(now);
        }
        if now.saturating_duration_since(last_hb) >= Duration::from_millis(900) {
            link.enqueue_heartbeat();
            last_hb = now;
        }
        sync_live_lvds_brightness(&link, shared);

        let ready = if initial_pending {
            initial_pending = false;
            true
        } else {
            irq_pin.wait_falling_or_poll(50)
        };

        if ready {
            let (tx, sent_data) = link.next_tx_frame();
            if spi.xfer_ok(&tx, &mut rx, link.link.cs_change) {
                link.on_rx_frame(&rx, sent_data);
                if link.ok_presses > last_ok_seen {
                    last_ok_seen = link.ok_presses;
                    shared
                        .ok_presses
                        .store(last_ok_seen as u32, Ordering::Release);
                }
                sync_live_lvds_brightness(&link, shared);
                if link.link.cs_change == 1 && !logged_cs_fallback {
                    logged_cs_fallback = true;
                    println!(
                        "GL_FLASH_HELPER_VIP_CS_FALLBACK: cs_change=1 after {} transfers",
                        link.link.transfers
                    );
                }
            }
        }
    }

    VipKeepaliveStats {
        transfers: link.link.transfers,
        rx_acks: link.link.rx_acks,
        rx_valid: link.link.rx_valid,
        rx_nacks: link.link.rx_nacks,
        hb_queued: link.link.hb_queued,
        wdi_kicks,
        cs_change: link.link.cs_change,
        illumination: link.illumination,
        last_lvds_brightness: shared.last_sent_brightness.load(Ordering::Acquire),
    }
}

/// Background Renesas VIP SPI + `DO_WDI` keepalive guard (joined cleanly before reboot).
/// Also tracks Commander `OK` (`0x009e`/`0x00ab`) edge presses and live CAN Day/Night + dimmer
/// illumination (`0x00E0`/`0x0118`) so Progress, Complete, and Error screens obey dash brightness
/// without starving the 20 s VIP watchdog.
pub(crate) struct VipKeepaliveGuard {
    stop: Arc<AtomicBool>,
    ok_presses: Arc<AtomicU32>,
    lvds_live: Arc<AtomicBool>,
    desired_brightness: Arc<AtomicU16>,
    last_sent_brightness: Arc<AtomicU16>,
    handle: Option<std::thread::JoinHandle<VipKeepaliveStats>>,
}

impl VipKeepaliveGuard {
    pub(super) fn ok_press_count(&self) -> u32 {
        self.ok_presses.load(Ordering::Acquire)
    }

    /// Return the latest VIP-decoded LVDS PWM target, falling back to daytime-readable
    /// [`LVDS_BRIGHTNESS_WAKE_SAFE`] if no `0x00E0` / `0x0118` frame has arrived yet.
    pub(crate) fn wake_brightness(&self) -> u16 {
        match self.desired_brightness.load(Ordering::Acquire) {
            BRIGHTNESS_UNSET => LVDS_BRIGHTNESS_WAKE_SAFE,
            pwm => pwm,
        }
    }

    /// Arm live LVDS UART1 brightness updates on the background VIP thread immediately after
    /// waking the panel at `current_pwm`.
    pub(crate) fn enable_live_lvds_brightness(&self, current_pwm: u16) {
        self.last_sent_brightness
            .store(current_pwm, Ordering::Release);
        self.lvds_live.store(true, Ordering::Release);
    }

    pub(crate) fn start() -> Result<Self, String> {
        Self::start_with_illumination(
            VipIlluminationState::default(),
            false,
            LVDS_BRIGHTNESS_WAKE_SAFE,
        )
    }

    pub(crate) fn start_with_illumination(
        initial_illumination: VipIlluminationState,
        lvds_live_init: bool,
        current_pwm: u16,
    ) -> Result<Self, String> {
        let spi = VipSpiDevice::open()?;
        let irq_pin = init_vip_gpio_pins();

        let stop = Arc::new(AtomicBool::new(false));
        let ok_presses = Arc::new(AtomicU32::new(0));
        let lvds_live = Arc::new(AtomicBool::new(lvds_live_init));
        let desired_brightness = Arc::new(AtomicU16::new(
            initial_illumination
                .desired_lvds_brightness
                .unwrap_or(BRIGHTNESS_UNSET),
        ));
        let last_sent_brightness = Arc::new(AtomicU16::new(current_pwm));
        let shared = VipLoopShared {
            stop: Arc::clone(&stop),
            ok_presses: Arc::clone(&ok_presses),
            lvds_live: Arc::clone(&lvds_live),
            desired_brightness: Arc::clone(&desired_brightness),
            last_sent_brightness: Arc::clone(&last_sent_brightness),
        };

        let handle = std::thread::Builder::new()
            .name("gl-vip-hb".to_string())
            .stack_size(128 * 1024)
            .spawn(move || run_vip_keepalive_loop(&spi, &irq_pin, initial_illumination, &shared))
            .map_err(|e| format!("spawn gl-vip-hb thread failed: {e}"))?;

        Ok(Self {
            stop,
            ok_presses,
            lvds_live,
            desired_brightness,
            last_sent_brightness,
            handle: Some(handle),
        })
    }

    pub(crate) fn stop_and_join(mut self) -> VipKeepaliveStats {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            h.join().unwrap_or_default()
        } else {
            VipKeepaliveStats::default()
        }
    }
}

impl Drop for VipKeepaliveGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}
