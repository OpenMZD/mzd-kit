// SPDX-License-Identifier: GPL-3.0-or-later
//! Owning Guest session, identity, opt-out capability, and USB bundle state controller.

use super::types::{classify_commander_input, EngineStepOutput, FirstCommanderRx};
use crate::flight::FlightRecorder;
use mzd_protocol::{
    HalEvent, MzdInputEvent, UsbBundleInfo, GUEST_CAP_BOOT_UI, GUEST_CAP_REVERSE_RENDER,
};

#[derive(Default)]
struct GuestOptOutCaps {
    /// Persistent `CAP_REVERSE_RENDER = 1` opt-out: once set by `CmdGuestReady`, survives Guest
    /// crash/disconnect for true zero DRM interference until an explicit `CmdGuestReady` clears it.
    reverse_render: bool,
    /// Persistent `GUEST_CAP_BOOT_UI = 1` opt-out: Guest renders its own USB OS bundle prompt
    /// from `EvtUsbBundleReady` with zero DRM interference from Layer 1.
    boot_ui: bool,
}

/// Owns Guest identity, readiness, opt-out flags, removable USB bundle tracking, WDI heartbeat
/// counter, and the one-shot first-commander input diagnostic latch.
pub(super) struct GuestSessionController {
    boot_phase: u8,
    hal_ready: bool,
    wdi_seq: u32,
    connected_count: usize,
    input_client_count: usize,
    first_commander_rx: Option<FirstCommanderRx>,
    primary_guest_id: Option<u64>,
    primary_guest_pid: Option<libc::pid_t>,
    backlight_scale_owner_id: Option<u64>,
    guest_ready: bool,
    opt_out: GuestOptOutCaps,
    last_heartbeat_ms: Option<u64>,
    usb_bundle: Option<UsbBundleInfo>,
    dismissed_bundle_key: Option<String>,
    last_effective_reverse: bool,
    sim_input_seq: u32,
}

impl GuestSessionController {
    pub(super) fn new(init_rev: bool) -> Self {
        Self {
            boot_phase: 0,
            hal_ready: false,
            wdi_seq: 0,
            connected_count: 0,
            input_client_count: 0,
            first_commander_rx: None,
            primary_guest_id: None,
            primary_guest_pid: None,
            backlight_scale_owner_id: None,
            guest_ready: false,
            opt_out: GuestOptOutCaps::default(),
            last_heartbeat_ms: None,
            usb_bundle: None,
            dismissed_bundle_key: None,
            last_effective_reverse: init_rev,
            sim_input_seq: 0,
        }
    }

    #[inline]
    pub(super) const fn boot_phase(&self) -> u8 {
        self.boot_phase
    }

    #[inline]
    pub(super) const fn hal_ready(&self) -> bool {
        self.hal_ready
    }

    #[inline]
    pub(super) const fn is_ready(&self) -> bool {
        self.guest_ready
    }

    #[inline]
    pub(super) const fn connected_count(&self) -> usize {
        self.connected_count
    }

    #[inline]
    pub(super) fn set_connected_count(&mut self, count: usize) {
        self.connected_count = count;
    }

    #[inline]
    pub(super) const fn input_client_count(&self) -> usize {
        self.input_client_count
    }

    #[inline]
    pub(super) fn set_input_client_count(&mut self, count: usize) {
        self.input_client_count = count;
    }

    #[inline]
    pub(super) const fn first_commander_rx(&self) -> Option<FirstCommanderRx> {
        self.first_commander_rx
    }

    #[inline]
    pub(super) const fn primary_guest_id(&self) -> Option<u64> {
        self.primary_guest_id
    }

    #[inline]
    pub(super) const fn primary_guest_pid(&self) -> Option<libc::pid_t> {
        self.primary_guest_pid
    }

    #[inline]
    pub(super) const fn reverse_render_opt_out(&self) -> bool {
        self.opt_out.reverse_render
    }

    #[inline]
    pub(super) const fn boot_ui_opt_out(&self) -> bool {
        self.opt_out.boot_ui
    }

    #[inline]
    pub(super) fn usb_bundle(&self) -> Option<&UsbBundleInfo> {
        self.usb_bundle.as_ref()
    }

    #[inline]
    pub(super) fn set_hal_ready(&mut self, ready: bool, flight: &mut FlightRecorder) {
        self.hal_ready = ready;
        if ready && self.boot_phase == 0 {
            self.boot_phase = 1;
            flight.record(0, "boot", "hal_ready boot_phase=1");
        }
    }

    #[inline]
    pub(super) fn on_wdi_kick(&mut self, seq: u32, uptime_ms: u64) -> HalEvent {
        self.wdi_seq = seq;
        HalEvent::WatchdogHeartbeat { seq, uptime_ms }
    }

    #[inline]
    pub(super) fn next_sim_input_seq(&mut self) -> u32 {
        self.sim_input_seq = self.sim_input_seq.wrapping_add(1);
        self.sim_input_seq
    }

    #[inline]
    pub(super) fn take_reverse_change(&mut self, rev_now: bool) -> bool {
        if rev_now != self.last_effective_reverse {
            self.last_effective_reverse = rev_now;
            true
        } else {
            false
        }
    }

    pub(super) fn is_authorized_primary(
        &self,
        client_id: u64,
        peer_pid: Option<libc::pid_t>,
    ) -> bool {
        if let Some(primary_id) = self.primary_guest_id {
            if client_id != primary_id {
                return false;
            }
        }
        if let (Some(primary_pid), Some(caller_pid)) = (self.primary_guest_pid, peer_pid) {
            if caller_pid != primary_pid {
                return false;
            }
        }
        true
    }

    pub(super) fn bind_primary_if_missing(
        &mut self,
        client_id: u64,
        peer_pid: Option<libc::pid_t>,
    ) {
        if client_id != 0 && self.primary_guest_id.is_none() {
            self.primary_guest_id = Some(client_id);
        }
        if peer_pid.is_some() && self.primary_guest_pid.is_none() {
            self.primary_guest_pid = peer_pid;
        }
    }

    pub(super) fn on_guest_ready(
        &mut self,
        caps: u32,
        peer_pid: Option<libc::pid_t>,
        client_id: u64,
        now_ms: u64,
    ) {
        if client_id != 0 {
            self.primary_guest_id = Some(client_id);
        }
        if peer_pid.is_some() {
            self.primary_guest_pid = peer_pid;
        }
        self.boot_phase = 2;
        self.guest_ready = true;
        self.opt_out.reverse_render = (caps & GUEST_CAP_REVERSE_RENDER) != 0;
        self.opt_out.boot_ui = (caps & GUEST_CAP_BOOT_UI) != 0;
        if self.last_heartbeat_ms.is_some() {
            self.last_heartbeat_ms = Some(now_ms);
        }
    }

    pub(super) fn on_claim_drm_master(
        &mut self,
        peer_pid: Option<libc::pid_t>,
        client_id: u64,
        now_ms: u64,
    ) {
        if client_id != 0 {
            self.primary_guest_id = Some(client_id);
        }
        if peer_pid.is_some() {
            self.primary_guest_pid = peer_pid;
        }
        if self.last_heartbeat_ms.is_some() {
            self.last_heartbeat_ms = Some(now_ms);
        }
    }

    pub(super) fn record_heartbeat(
        &mut self,
        client_id: u64,
        peer_pid: Option<libc::pid_t>,
        now_ms: u64,
    ) -> bool {
        if !self.is_authorized_primary(client_id, peer_pid) {
            return false;
        }
        self.bind_primary_if_missing(client_id, peer_pid);
        self.last_heartbeat_ms = Some(now_ms);
        true
    }

    pub(super) fn track_backlight_scale_owner(
        &mut self,
        client_id: u64,
        clamped_pct: u8,
        clamped_ramp: u16,
    ) {
        if client_id != 0
            && (self.primary_guest_id.is_none() || self.primary_guest_id == Some(client_id))
        {
            if clamped_pct < 100 || clamped_ramp > 0 {
                self.backlight_scale_owner_id = Some(client_id);
            } else if self.backlight_scale_owner_id == Some(client_id) {
                self.backlight_scale_owner_id = None;
            }
        }
    }

    #[inline]
    pub(super) fn clear_backlight_scale_owner(&mut self) {
        self.backlight_scale_owner_id = None;
    }

    #[inline]
    pub(super) fn owns_backlight_scale(&self, client_id: u64) -> bool {
        self.backlight_scale_owner_id == Some(client_id)
    }

    /// Clear primary guest identity and return whether `guest_ready` was previously `true`.
    pub(super) fn clear_primary_guest(&mut self) -> bool {
        let was_ready = self.guest_ready;
        self.guest_ready = false;
        self.primary_guest_id = None;
        self.primary_guest_pid = None;
        self.last_heartbeat_ms = None;
        was_ready
    }

    pub(super) fn clear_heartbeat(&mut self) {
        self.last_heartbeat_ms = None;
    }

    pub(super) fn record_first_commander_rx(
        &mut self,
        ev: &MzdInputEvent,
        now_ms: u64,
        stealth_dark: bool,
        screen_off: bool,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        if self.first_commander_rx.is_some() {
            return;
        }
        if let Some(kind) = classify_commander_input(ev) {
            let rec = FirstCommanderRx {
                mono_ms: now_ms,
                kind,
                input_client_connected: self.input_client_count > 0,
                stealth_dark,
                screen_off,
            };
            self.first_commander_rx = Some(rec);
            out.first_commander_rx = Some(rec);
            flight.record(now_ms, "input", &rec.format_summary());
        }
    }

    pub(super) fn bundle_fingerprint(info: &UsbBundleInfo) -> String {
        if !info.sha256.is_empty() {
            info.sha256.clone()
        } else {
            format!("{}::{}", info.name, info.bundle_dir)
        }
    }

    pub(super) fn current_bundle_key(&self) -> Option<String> {
        self.usb_bundle.as_ref().map(Self::bundle_fingerprint)
    }

    pub(super) fn dismiss_current_bundle(&mut self) {
        self.dismissed_bundle_key = self.current_bundle_key();
    }

    pub(super) fn clear_dismissed_bundle(&mut self) {
        self.dismissed_bundle_key = None;
    }

    pub(super) fn update_usb_bundle(&mut self, next: Option<UsbBundleInfo>) -> bool {
        if next == self.usb_bundle {
            return false;
        }
        self.usb_bundle = next;
        if let Some(ref info) = self.usb_bundle {
            let fp = Self::bundle_fingerprint(info);
            if self.dismissed_bundle_key.as_deref() != Some(fp.as_str()) {
                self.dismissed_bundle_key = None;
            }
        } else {
            self.dismissed_bundle_key = None;
        }
        true
    }

    pub(super) fn is_boot_prompt_eligible_for_bundle(&self) -> bool {
        if self.opt_out.boot_ui {
            return false;
        }
        let Some(ref info) = self.usb_bundle else {
            return false;
        };
        if !info.present {
            return false;
        }
        let fp = Self::bundle_fingerprint(info);
        self.dismissed_bundle_key.as_deref() != Some(fp.as_str())
    }
}
