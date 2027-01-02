// SPDX-License-Identifier: GPL-3.0-or-later
//! Live Renesas VIP SPI + `DO_WDI` / `0x0030` heartbeat keepalive controller for standalone menu.

#![forbid(unsafe_code)]

use super::gpio_lvds::kick_hw_wdi;
use super::vip_protocol::{
    pump_vip_burst, VipMenuLink, VipPumpStats, VIP_IRQ_ALIASES, VIP_IRQ_GPIO, VIP_PUMP_MAX_BURST,
};
use crate::state::MenuInput;
use mzd_boot_kexec::vip::{VipIrqPin, VipSpiDevice};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

/// Owns the live Renesas VIP SPI transport, IRQ pin, and `DO_WDI` / `0x0030` heartbeat timers
/// so keepalive pumping can be borrowed cleanly alongside media scanners during worker joins.
pub(super) struct VipKeepalive {
    vip_irq: VipIrqPin,
    spi: Option<VipSpiDevice>,
    pub(super) link: VipMenuLink,
    last_wdi: Instant,
    last_hb: Instant,
    discard_events: Vec<MenuInput>,
}

impl VipKeepalive {
    pub(super) fn open() -> Self {
        let vip_irq =
            VipIrqPin::open_at(Path::new("/sys/class/gpio"), VIP_IRQ_GPIO, &VIP_IRQ_ALIASES);
        // Open VIP SPI + kick DO_WDI BEFORE any USB settle wait or DRM modeset so warm-Stock
        // active-mode (~7 s) watchdog stays continuously fed from t=0! Fail loudly on open error
        // (never silently swallow `/dev/spidev1.0` errors!).
        let spi = match VipSpiDevice::open() {
            Ok(dev) => Some(dev),
            Err(e) => {
                crate::diag_log::log_stderr(&format!("MZD_BOOT_VIP_OPEN_ERR: {e}"));
                None
            }
        };
        let mut link = VipMenuLink::new();
        link.enqueue_startup_handshake();
        link.enqueue_heartbeat();
        kick_hw_wdi();
        let now = Instant::now();
        Self {
            vip_irq,
            spi,
            link,
            last_wdi: now,
            last_hb: now,
            discard_events: Vec::new(),
        }
    }

    pub(super) fn pump(&mut self, out_events: &mut Vec<MenuInput>) -> VipPumpStats {
        let now = Instant::now();
        if now.saturating_duration_since(self.last_wdi) >= Duration::from_millis(350) {
            kick_hw_wdi();
            self.last_wdi = now;
        }
        if now.saturating_duration_since(self.last_hb) >= Duration::from_millis(850) {
            self.link.enqueue_heartbeat();
            self.last_hb = now;
        }
        if let Some(ref dev) = self.spi {
            pump_vip_burst(
                &mut self.link,
                out_events,
                VIP_PUMP_MAX_BURST,
                self.vip_irq.is_open(),
                |tx, rx, cs_change| dev.xfer_ok(tx, rx, cs_change),
                || self.vip_irq.is_asserted(),
                thread::sleep,
            )
        } else {
            VipPumpStats::default()
        }
    }

    pub(super) fn pump_discard(&mut self) {
        let mut scratch = std::mem::take(&mut self.discard_events);
        let _ = self.pump(&mut scratch);
        scratch.clear();
        self.discard_events = scratch;
    }
}
