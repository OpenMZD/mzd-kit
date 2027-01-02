// SPDX-License-Identifier: GPL-3.0-or-later
//! Background Renesas VIP SPI (`/dev/spidev1.0`) + `DO_WDI` keepalive guard thread.

use super::display_wait::send_lvds_brightness_best_effort;
use super::{POLLERR, POLLPRI, PollFd, poll};
use crate::pid1_helper::{
    HW_WDI_ALIASES, HW_WDI_DISABLE_ALIASES, HW_WDI_DISABLE_GPIO, HW_WDI_GPIO,
    LVDS_BRIGHTNESS_WAKE_SAFE, VIP_FRAME_LEN, VIP_IRQ_GPIO, VipIlluminationState,
    VipKeepaliveStats, VipLinkMini, find_exported_sysfs_gpio_dir, set_sysfs_gpio_output,
};
use mzd_boot_kexec::vip::VipSpiDevice;
use std::ffi::c_int;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::time::{Duration, Instant};

const BRIGHTNESS_UNSET: u16 = u16::MAX;

fn kick_hw_wdi_dir(wdi_dir: &Path) -> std::io::Result<()> {
    let val_path = wdi_dir.join("value");
    std::fs::write(&val_path, "1\n")?;
    std::thread::sleep(Duration::from_micros(300));
    std::fs::write(&val_path, "0\n")?;
    Ok(())
}

fn setup_sysfs_gpio_falling_irq(gpio: u32) -> std::io::Result<File> {
    let _ = std::fs::write("/sys/class/gpio/export", format!("{gpio}\n"));
    let base = format!("/sys/class/gpio/gpio{gpio}");
    std::fs::write(format!("{base}/direction"), "in\n")?;
    let _ = std::fs::write(format!("{base}/active_low"), "0\n");
    std::fs::write(format!("{base}/edge"), "falling\n")?;
    let mut f = File::open(format!("{base}/value"))?;
    let mut dummy = [0u8; 8];
    let _ = f.read(&mut dummy);
    Ok(f)
}

fn is_irq_low(irq_gpio: &mut Option<File>) -> bool {
    let Some(f) = irq_gpio.as_mut() else {
        return false;
    };
    let mut buf = [0u8; 8];
    let _ = f.seek(SeekFrom::Start(0));
    f.read(&mut buf)
        .ok()
        .is_some_and(|n| n > 0 && buf[0] == b'0')
}

fn wait_vip_irq(irq_gpio: &mut Option<File>, timeout_ms: c_int) -> bool {
    let Some(f) = irq_gpio.as_mut() else {
        std::thread::sleep(Duration::from_millis(timeout_ms.max(1) as u64));
        return true; // fallback periodic poll when GPIO42 sysfs is unavailable
    };
    let mut pfd = PollFd {
        fd: f.as_raw_fd(),
        events: POLLPRI | POLLERR,
        revents: 0,
    };
    // SAFETY: Valid PollFd pointer for 1 open fd.
    let rc = unsafe { poll(&mut pfd, 1, timeout_ms) };
    if rc > 0 {
        let mut buf = [0u8; 8];
        let _ = f.seek(SeekFrom::Start(0));
        let _ = f.read(&mut buf);
        return true;
    }
    if rc == 0 {
        return is_irq_low(irq_gpio);
    }
    false
}

fn init_vip_gpio_pins() -> (PathBuf, Option<File>) {
    // Belt-and-suspenders HW WDI safety: keep DO_WDI_DISABLE (`Watchdog Disable` / gpio87)
    // HIGH and pulse DO_WDI (`Watchdog Interrupt` / gpio84) every 400 ms alongside VIP SPI
    // 0x0030 heartbeats!
    if let Err(e) = set_sysfs_gpio_output(HW_WDI_DISABLE_GPIO, &HW_WDI_DISABLE_ALIASES, true) {
        eprintln!("GL_FLASH_HELPER_WDI_DISABLE_WARN: {e}");
    }
    let wdi_dir = set_sysfs_gpio_output(HW_WDI_GPIO, &HW_WDI_ALIASES, false).unwrap_or_else(|e| {
        eprintln!("GL_FLASH_HELPER_WDI_INIT_WARN: {e}");
        find_exported_sysfs_gpio_dir(Path::new("/sys/class/gpio"), &HW_WDI_ALIASES, HW_WDI_GPIO)
            .unwrap_or_else(|| PathBuf::from(format!("/sys/class/gpio/gpio{HW_WDI_GPIO}")))
    });
    let irq_gpio = match setup_sysfs_gpio_falling_irq(VIP_IRQ_GPIO) {
        Ok(f) => Some(f),
        Err(e) => {
            eprintln!("GL_FLASH_HELPER_VIP_IRQ_WARN: gpio{VIP_IRQ_GPIO}: {e}");
            None
        }
    };
    (wdi_dir, irq_gpio)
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
    wdi_dir: &Path,
    mut irq_gpio: Option<File>,
    initial_illumination: VipIlluminationState,
    shared: &VipLoopShared,
) -> VipKeepaliveStats {
    let mut link = VipLinkMini::new();
    link.seed_illumination(initial_illumination);
    link.enqueue_startup_handshake();
    let mut last_hb = Instant::now();
    let mut last_wdi: Option<Instant> = None;
    let mut wdi_kicks: u64 = 0;
    let mut initial_pending = is_irq_low(&mut irq_gpio);
    let mut logged_cs_fallback = false;
    let mut last_ok_seen: u64 = 0;
    let mut rx = [0u8; VIP_FRAME_LEN];

    while !shared.stop.load(Ordering::Acquire) {
        let now = Instant::now();
        let wdi_due = last_wdi
            .is_none_or(|prev| now.saturating_duration_since(prev) >= Duration::from_millis(400));
        if wdi_due {
            if kick_hw_wdi_dir(wdi_dir).is_ok() {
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
            wait_vip_irq(&mut irq_gpio, 50)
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
        let (wdi_dir, irq_gpio) = init_vip_gpio_pins();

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
            .spawn(move || {
                run_vip_keepalive_loop(&spi, &wdi_dir, irq_gpio, initial_illumination, &shared)
            })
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
