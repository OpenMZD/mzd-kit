// SPDX-License-Identifier: GPL-3.0-or-later
//! The car's AUX jack (`docs/PROTOCOL_V1.md` §6.18): whether something is plugged in, as the tuner
//! unit reports it. The sound goes straight from the jack to the amplifier.

use crate::bus::TauStatusSnapshot;

/// A plug can lose contact for a moment, and after the ignition comes on the tuner unit may need some
/// time to notice it. Only then does the driver get another source.
pub const AUX_GONE_MS: u64 = 5_000;

#[derive(Debug, Default)]
pub struct AuxJack {
    connected: bool,
    gone_since_ms: Option<u64>,
}

impl AuxJack {
    pub fn is_connected(&self) -> bool {
        self.connected
    }

    /// A tuner unit that sleeps or does not answer knows nothing about the jack.
    pub fn on_tau_status(&mut self, status: &TauStatusSnapshot, now_ms: u64) {
        match status.aux_connect {
            Some(aux @ (0 | 1)) if !status.is_not_ready() => self.set_connected(aux == 1, now_ms),
            _ => {}
        }
    }

    pub fn set_connected(&mut self, connected: bool, now_ms: u64) {
        if connected != self.connected {
            self.connected = connected;
            self.gone_since_ms = (!connected).then_some(now_ms);
        }
    }

    /// `true` once, when what was plugged in is gone for good.
    pub fn is_unplugged_now(&mut self, now_ms: u64) -> bool {
        let is_gone = self
            .gone_since_ms
            .is_some_and(|t| now_ms.saturating_sub(t) >= AUX_GONE_MS);
        if is_gone {
            self.gone_since_ms = None;
        }
        is_gone
    }
}
