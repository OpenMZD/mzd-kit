// SPDX-License-Identifier: GPL-3.0-or-later
//! Background Linux hardware worker threads (`mzd-rev-gpio`, `mzd-vip`, `mzd-lvds`, `mzd-rds`,
//! `mzd-gnss`, `mzd-usb-probe`) plus portable post-DRM LVDS cold-wake synchronization state.

#[cfg(test)]
mod tests;
#[cfg(target_os = "linux")]
mod threads;

#[cfg(target_os = "linux")]
use crate::inbox::PriorityHwInbox;
#[cfg(target_os = "linux")]
use mzd_hal_mazda_gen1::vip::VipMessage;
#[cfg(target_os = "linux")]
use mzd_hal_mazda_gen1::vip_capture::VipCaptureConfig;
#[cfg(target_os = "linux")]
use mzdd_core::reverse::DualSourceReverse;
#[cfg(target_os = "linux")]
use std::collections::VecDeque;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32};
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex};

/// Post-DRM LVDS cold-wake & brightness synchronization state used by `mzd-lvds`.
///
/// The Mazda3 7" LVDS Display MCU ignores UART1 wake & PWM commands received before the i.MX6Q
/// LDB pixel clock is locked by `drmModeSetCrtc`. Gating `send_cold_wake()` + initial PWM on
/// `wake_gen` bumps (emitted strictly after `CmdGuestReady` or `DRM_FAILOVER` `SETCRTC`)
/// guarantees zero pre-Frame-0 flashes and deterministic bright-from-cold-boot illumination!
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct LvdsSyncState {
    seen_wake_gen: u32,
    has_modeset: bool,
    pending_wake: bool,
    last_pwm: Option<u16>,
    in_sleep_mode: bool,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LvdsSyncAction {
    None,
    ColdWakeAndSetBrightness(u16),
    SetBrightness(u16),
    SleepDark,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl LvdsSyncState {
    pub(crate) fn next_action(
        &mut self,
        target_pwm: u16,
        wake_gen: u32,
        stealth_dark: bool,
    ) -> LvdsSyncAction {
        if wake_gen != self.seen_wake_gen {
            self.seen_wake_gen = wake_gen;
            self.has_modeset = true;
            self.pending_wake = true;
            self.in_sleep_mode = false;
        }
        if !self.has_modeset {
            return LvdsSyncAction::None;
        }
        if target_pwm > 0
            && (self.pending_wake || self.in_sleep_mode || self.last_pwm.unwrap_or(0) == 0)
        {
            return LvdsSyncAction::ColdWakeAndSetBrightness(target_pwm);
        }
        if target_pwm == 0 && stealth_dark {
            if !self.in_sleep_mode {
                return LvdsSyncAction::SleepDark;
            }
            return LvdsSyncAction::None;
        }
        if self.last_pwm != Some(target_pwm) && (target_pwm > 0 || self.last_pwm.is_some()) {
            return LvdsSyncAction::SetBrightness(target_pwm);
        }
        LvdsSyncAction::None
    }

    pub(crate) fn record_brightness_applied(&mut self, pwm: u16) {
        self.last_pwm = Some(pwm);
        self.in_sleep_mode = false;
        if pwm > 0 {
            self.pending_wake = false;
        }
    }

    pub(crate) fn record_sleep_applied(&mut self) {
        self.last_pwm = Some(0);
        self.in_sleep_mode = true;
        // Keep `pending_wake = true` so exiting SleepDark MUST run `ColdWakeAndSetBrightness`.
        self.pending_wake = true;
    }
}

/// Elevate the calling Linux thread's scheduling niceness (e.g. `-10` for `mzdd-reactor` and
/// `mzd-vip` so 100 Hz LVDS touch & Commander frames never stall behind CPU0 background tasks).
/// Linux NPTL `setpriority(PRIO_PROCESS, 0, nice)` applies strictly to the calling thread.
/// Non-fatal on unprivileged test/container environments (`EACCES`/`EPERM`).
#[cfg(target_os = "linux")]
pub(crate) fn set_current_thread_nice(label: &str, nice_val: libc::c_int) {
    let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, nice_val) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if !matches!(err.raw_os_error(), Some(libc::EACCES) | Some(libc::EPERM)) {
            eprintln!("mzdd: setpriority({label}, {nice_val}) failed: {err}");
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) struct LinuxWorkerArgs {
    pub(crate) dual_rev: Arc<DualSourceReverse>,
    pub(crate) init_acc: bool,
    pub(crate) desired_pwm: Arc<AtomicU16>,
    pub(crate) stealth_dark: Arc<AtomicBool>,
    pub(crate) lvds_wake_gen: Arc<AtomicU32>,
    pub(crate) lvds_sleep_on_stop: Arc<AtomicBool>,
    pub(crate) inbox: Arc<PriorityHwInbox>,
    pub(crate) vip_tx_queue: Arc<Mutex<VecDeque<VipMessage>>>,
    pub(crate) vip_capture: Option<VipCaptureConfig>,
    pub(crate) stock_backup: PathBuf,
    pub(crate) gnss_dev: Option<PathBuf>,
    pub(crate) path_a_installed: bool,
    pub(crate) live_usb: bool,
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) wake: mzdd_core::server::WakeupHandle,
}

#[cfg(target_os = "linux")]
pub(crate) fn spawn_linux_workers(args: LinuxWorkerArgs) -> Vec<std::thread::JoinHandle<()>> {
    threads::spawn_all(args)
}
