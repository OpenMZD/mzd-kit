// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware ACC GPIO debouncer, smart camera power policy, early-boot `Back` hold trigger,
//! and fail-closed lifecycle/flash safety interlocks.

use super::{SafeShutdownLatch, GPIO106_DEBOUNCE_SAMPLES, STOCK_FFX00_BACKUP_BYTES};
use mzd_protocol::{CarKey, InterlockBlock};
use std::fs;
use std::path::Path;

/// Portable edge-triggered `GPIO106` (`DI_ACC_SENSE`, `GPIO4_IO10`, active-low) glitch debouncer.
///
/// Mazda Connect Gen-1 hardware polarity:
/// - Raw sysfs `0` (`lo`) -> `ACC ON` (`true`)
/// - Raw sysfs `1` (`hi`) -> `ACC OFF` (`false`)
///
/// Requires [`GPIO106_DEBOUNCE_SAMPLES`] (`3` consecutive `5 ms` samples = `15 ms`) of a changed
/// state before emitting `Some(acc_on)`. Emits strictly on confirmed edges so steady bench CMUs
/// (`raw == 0` continuously) emit zero spurious edges.
/// Transient sysfs read errors (`Err(())`) hold the last confirmed state and reset any pending
/// transition streak (fail-safe: never triggers a false ACC-OFF shutdown on a sysfs glitch).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccGpioDebouncer {
    confirmed_acc_on: bool,
    pending_streak: u8,
}

impl AccGpioDebouncer {
    pub const fn new(init_acc_on: bool) -> Self {
        Self {
            confirmed_acc_on: init_acc_on,
            pending_streak: 0,
        }
    }

    #[inline]
    pub const fn confirmed_acc_on(&self) -> bool {
        self.confirmed_acc_on
    }

    /// Feed one raw active-low `GPIO106` reading (`Ok(true)` = raw high = ACC OFF;
    /// `Ok(false)` = raw low = ACC ON; `Err(())` = sysfs fault).
    /// Returns `Some(new_acc_on)` strictly on a confirmed edge.
    #[inline]
    pub fn sample_raw_high(&mut self, reading: Result<bool, ()>) -> Option<bool> {
        let Ok(raw_high) = reading else {
            self.pending_streak = 0;
            return None;
        };
        let acc_on = !raw_high;
        if acc_on == self.confirmed_acc_on {
            self.pending_streak = 0;
            return None;
        }
        self.pending_streak = self.pending_streak.saturating_add(1);
        if self.pending_streak >= GPIO106_DEBOUNCE_SAMPLES {
            self.confirmed_acc_on = acc_on;
            self.pending_streak = 0;
            return Some(acc_on);
        }
        None
    }
}

/// Smart camera power keep-warm policy (auto-managed in Layer 1).
#[derive(Debug, Default, Clone)]
pub struct CameraPowerPolicy {
    last_enabled: Option<bool>,
    high_speed_since_ms: Option<u64>,
    last_reverse_exit_ms: Option<u64>,
    was_reverse: bool,
}

impl CameraPowerPolicy {
    pub const COOLDOWN_MS: u64 = 30_000;
    pub const HIGH_SPEED_OFF_HOLD_MS: u64 = 10_000;
    pub const SPEED_OFF_THRESHOLD_X10: u16 = 200; // 20.0 km/h
    pub const SPEED_ON_THRESHOLD_X10: u16 = 150; // 15.0 km/h

    /// Last camera power rail state (`0x004B`) emitted by this policy, if evaluated.
    #[inline]
    pub const fn last_enabled(&self) -> Option<bool> {
        self.last_enabled
    }

    pub fn evaluate(
        &mut self,
        now_ms: u64,
        reverse_active: bool,
        powerdown_or_sleep: bool,
        camera_detected: bool,
        speed_kph_x10: u16,
    ) -> Option<bool> {
        if self.was_reverse && !reverse_active {
            self.last_reverse_exit_ms = Some(now_ms);
        }
        self.was_reverse = reverse_active;

        let desired = if reverse_active {
            self.high_speed_since_ms = None;
            true
        } else if powerdown_or_sleep {
            self.high_speed_since_ms = None;
            false
        } else {
            let in_boot_window = now_ms < Self::COOLDOWN_MS;
            let in_post_rev = self
                .last_reverse_exit_ms
                .is_some_and(|t| now_ms.saturating_sub(t) < Self::COOLDOWN_MS);
            if in_boot_window || in_post_rev {
                self.high_speed_since_ms = None;
                true
            } else if !camera_detected {
                false
            } else if speed_kph_x10 >= Self::SPEED_OFF_THRESHOLD_X10 {
                let start = *self.high_speed_since_ms.get_or_insert(now_ms);
                now_ms.saturating_sub(start) < Self::HIGH_SPEED_OFF_HOLD_MS
            } else if speed_kph_x10 <= Self::SPEED_ON_THRESHOLD_X10 {
                self.high_speed_since_ms = None;
                true
            } else {
                self.last_enabled.unwrap_or(true)
            }
        };

        if self.last_enabled != Some(desired) {
            self.last_enabled = Some(desired);
            Some(desired)
        } else {
            None
        }
    }
}

/// Early-boot window (`4.0 s`) during which a fresh `Back` (`0x00b3`/`0x009b`) press can start a
/// hold to enter `/bin/mzd-boot menu` (`0 ms` idle overhead when `Back` is not pressed).
pub const EARLY_BOOT_BACK_WINDOW_MS: u64 = 4_000;

/// Continuous `Back` hold duration (`1.2 s`) required during the early-boot window so brief
/// accidental taps never jump out of the Guest OS while a deliberate press-and-hold always enters
/// `mzd-boot menu` reliably.
pub const EARLY_BOOT_BACK_HOLD_MS: u64 = 1_200;

/// Zero-overhead early-boot `Hold Back while booting` handoff detector.
#[derive(Debug, Clone)]
pub struct EarlyBootBackTrigger {
    armed: bool,
    back_pressed_since_ms: Option<u64>,
}

impl Default for EarlyBootBackTrigger {
    fn default() -> Self {
        Self::new(false)
    }
}

impl EarlyBootBackTrigger {
    pub const fn new(already_ran: bool) -> Self {
        Self {
            armed: !already_ran,
            back_pressed_since_ms: None,
        }
    }

    pub fn is_armed(&self) -> bool {
        self.armed
    }

    /// Monotonic deadline (`ms`) of an active early-boot `Back` hold, if any.
    pub fn hold_deadline_ms(&self) -> Option<u64> {
        if self.armed {
            self.back_pressed_since_ms
                .map(|t0| t0.saturating_add(EARLY_BOOT_BACK_HOLD_MS))
        } else {
            None
        }
    }

    pub fn disarm(&mut self) {
        self.armed = false;
        self.back_pressed_since_ms = None;
    }

    fn check_hold_elapsed(&mut self, now_ms: u64) -> bool {
        if let Some(t0) = self.back_pressed_since_ms {
            if now_ms.saturating_sub(t0) >= EARLY_BOOT_BACK_HOLD_MS {
                self.armed = false;
                self.back_pressed_since_ms = None;
                return true;
            }
        }
        false
    }

    pub fn tick(&mut self, now_ms: u64, reverse_active: bool, speed_kph_x10: u16) -> bool {
        if !self.armed {
            return false;
        }
        if reverse_active || speed_kph_x10 > 0 {
            self.back_pressed_since_ms = None;
            if now_ms > EARLY_BOOT_BACK_WINDOW_MS {
                self.armed = false;
            }
            return false;
        }
        if self.back_pressed_since_ms.is_some() {
            return self.check_hold_elapsed(now_ms);
        }
        if now_ms > EARLY_BOOT_BACK_WINDOW_MS {
            self.armed = false;
        }
        false
    }

    pub fn on_key(
        &mut self,
        key: CarKey,
        pressed: bool,
        now_ms: u64,
        reverse_active: bool,
        speed_kph_x10: u16,
    ) -> bool {
        if key != CarKey::Back {
            return false;
        }
        if !pressed {
            self.back_pressed_since_ms = None;
            if now_ms > EARLY_BOOT_BACK_WINDOW_MS {
                self.armed = false;
            }
            return false;
        }
        if !self.armed {
            return false;
        }
        if reverse_active || speed_kph_x10 > 0 {
            self.back_pressed_since_ms = None;
            return false;
        }
        if self.back_pressed_since_ms.is_none() {
            if now_ms > EARLY_BOOT_BACK_WINDOW_MS {
                self.armed = false;
                return false;
            }
            self.back_pressed_since_ms = Some(now_ms);
        }
        self.check_hold_elapsed(now_ms)
    }
}

/// Verify `/lib/stock/ffx00-stock.bin` is a regular non-symlink file of exact size (`3,985,408 B`).
pub fn verify_stock_backup(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    meta.file_type().is_file() && meta.len() == STOCK_FFX00_BACKUP_BYTES
}

/// Whether the 12 V rail meets the fail-closed `MIN_SAFE_BATTERY_MV` flash guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatteryFlashGate {
    Insufficient,
    Safe,
}

/// Verification status of the internal `/lib/stock/ffx00-stock.bin` recovery image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StockBackupStatus {
    Unverified,
    Verified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterlockInputs {
    pub reverse_active: bool,
    pub acc_on: bool,
    pub safe_shutdown: SafeShutdownLatch,
    pub vip_alive: bool,
    pub speed_kph_x10: u16,
    pub battery_gate: BatteryFlashGate,
    pub stock_backup: StockBackupStatus,
}

const fn evaluate_base_motion_interlock(inp: InterlockInputs) -> InterlockBlock {
    if inp.reverse_active {
        return InterlockBlock::Reverse;
    }
    if !inp.acc_on || inp.safe_shutdown.is_seen() {
        return InterlockBlock::AccOff;
    }
    if !inp.vip_alive {
        return InterlockBlock::StaleVip;
    }
    if inp.speed_kph_x10 > 0 {
        return InterlockBlock::NotParked;
    }
    InterlockBlock::None
}

pub const fn evaluate_lifecycle_interlock(
    inp: InterlockInputs,
    require_battery: bool,
) -> InterlockBlock {
    let base = evaluate_base_motion_interlock(inp);
    if !matches!(base, InterlockBlock::None) {
        return base;
    }
    if require_battery && matches!(inp.battery_gate, BatteryFlashGate::Insufficient) {
        return InterlockBlock::LowBattery;
    }
    if matches!(inp.stock_backup, StockBackupStatus::Unverified) {
        return InterlockBlock::UnverifiedBackup;
    }
    InterlockBlock::None
}

/// Fail-closed interlock for non-flash-writing Live-USB kexec (`CmdUsbUpdate { mode: Try }`).
///
/// Requires stationary (`0 km/h`), `ACC ON`, live VIP link, and non-Reverse, without requiring
/// `>= 11.0 V` flash voltage or an internal `/lib/stock/ffx00-stock.bin` backup.
pub const fn evaluate_usb_try_interlock(inp: InterlockInputs) -> InterlockBlock {
    evaluate_base_motion_interlock(inp)
}
