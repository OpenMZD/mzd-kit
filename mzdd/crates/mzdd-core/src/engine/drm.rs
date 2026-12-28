// SPDX-License-Identifier: GPL-3.0-or-later
//! Owning DRM-master failover controller, USB boot-prompt / boot-menu handover, and Guest
//! connect/disconnect/eviction orchestration.

use super::state::MzdCoreEngine;
use super::types::{DrmFailoverMode, EngineStepOutput};
use super::{BOOT_PROMPT_YIELD_TIMEOUT_MS, CRASH_LOOP_BANNER_THRESHOLD, DRM_YIELD_TIMEOUT_MS};
use mzd_protocol::{DrmYieldReason, HalEvent};

/// Owns Layer-1 DRM-master failover mode, cooperative yield deadlines, and unready crash counter.
#[derive(Default)]
pub(super) struct DrmFailoverController {
    guest_drm_yielded: bool,
    yield_deadline_ms: Option<u64>,
    boot_prompt_yield_deadline_ms: Option<u64>,
    boot_menu_yield_deadline_ms: Option<u64>,
    boot_menu_drm_active: bool,
    consec_crashes_without_ready: u8,
    mode: DrmFailoverMode,
}

impl DrmFailoverController {
    #[inline]
    pub(super) const fn mode(&self) -> DrmFailoverMode {
        self.mode
    }

    #[inline]
    pub(super) fn is_active(&self) -> bool {
        self.mode != DrmFailoverMode::Off || self.boot_menu_drm_active
    }

    #[inline]
    pub(super) const fn is_boot_menu_yield_pending(&self) -> bool {
        self.boot_menu_yield_deadline_ms.is_some()
    }

    #[inline]
    pub(super) const fn yield_deadlines(&self) -> [Option<u64>; 3] {
        [
            self.yield_deadline_ms,
            self.boot_prompt_yield_deadline_ms,
            self.boot_menu_yield_deadline_ms,
        ]
    }

    #[inline]
    pub(super) fn clear_guest_yielded(&mut self) {
        self.guest_drm_yielded = false;
    }

    #[inline]
    pub(super) fn mark_guest_yielded(&mut self) {
        self.guest_drm_yielded = true;
    }

    #[inline]
    pub(super) const fn guest_yielded(&self) -> bool {
        self.guest_drm_yielded
    }

    #[inline]
    pub(super) fn set_boot_menu_active(&mut self, active: bool) {
        self.boot_menu_drm_active = active;
    }

    #[inline]
    pub(super) fn finish_boot_menu_active(&mut self) -> bool {
        if self.boot_menu_drm_active {
            self.boot_menu_drm_active = false;
            self.guest_drm_yielded = false;
            true
        } else {
            false
        }
    }

    #[inline]
    pub(super) fn arm_boot_menu_yield(&mut self, deadline_ms: u64) {
        self.boot_menu_yield_deadline_ms = Some(deadline_ms);
    }

    #[inline]
    pub(super) fn clear_boot_menu_yield(&mut self) {
        self.boot_menu_yield_deadline_ms = None;
    }

    #[inline]
    pub(super) fn on_guest_ready(&mut self) {
        self.guest_drm_yielded = false;
        self.boot_prompt_yield_deadline_ms = None;
        self.consec_crashes_without_ready = 0;
    }

    #[inline]
    pub(super) fn on_claim_drm_master(&mut self) {
        self.guest_drm_yielded = false;
        self.yield_deadline_ms = None;
        self.boot_prompt_yield_deadline_ms = None;
    }

    #[inline]
    pub(super) fn on_guest_yielded(&mut self) -> bool {
        self.guest_drm_yielded = true;
        self.yield_deadline_ms = None;
        self.boot_prompt_yield_deadline_ms = None;
        self.boot_menu_yield_deadline_ms.take().is_some()
    }

    #[inline]
    pub(super) fn on_primary_cleared(&mut self) {
        self.guest_drm_yielded = false;
        self.yield_deadline_ms = None;
        self.boot_prompt_yield_deadline_ms = None;
    }

    #[inline]
    pub(super) fn record_unready_crash(&mut self) -> u8 {
        self.consec_crashes_without_ready = self.consec_crashes_without_ready.saturating_add(1);
        self.consec_crashes_without_ready
    }

    #[inline]
    pub(super) fn take_boot_menu_yield_if_ready(&mut self) -> bool {
        self.boot_menu_yield_deadline_ms.take().is_some()
    }

    #[inline]
    pub(super) fn clear_boot_prompt_yield(&mut self) {
        self.boot_prompt_yield_deadline_ms = None;
    }

    pub(super) fn poll_boot_menu_yield_timeout(
        &mut self,
        now_ms: u64,
        rev: bool,
        speed_kph_x10: u16,
    ) -> bool {
        if let Some(deadline) = self.boot_menu_yield_deadline_ms {
            if rev || speed_kph_x10 > 0 {
                self.boot_menu_yield_deadline_ms = None;
            } else if now_ms >= deadline {
                self.boot_menu_yield_deadline_ms = None;
                return true;
            }
        }
        false
    }
}

impl MzdCoreEngine {
    pub fn on_guest_count_changed(&mut self, count: usize, now_ms: u64) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.guest.set_connected_count(count);
        if count == 0 {
            if self.guest.clear_primary_guest() {
                out.healthy_file_state = Some(false);
            }
            self.guest.clear_backlight_scale_owner();
            self.drm.on_primary_cleared();
            if self.backlight.reset_transient_scale() {
                let eff_pwm = self.effective_lvds_pwm();
                out.desired_pwm = Some(eff_pwm);
                self.flight.record(
                    now_ms,
                    "display",
                    &format!("scale=100% ramp=0ms pwm={eff_pwm} (guest disconnect)"),
                );
            }
            self.hud.clear_for_safety(
                "guest_disconnect",
                &mut self.oem,
                &mut self.hud_tx,
                now_ms,
                &mut self.flight,
                &mut out,
            );
            if self.drm.take_boot_menu_yield_if_ready() && !self.dual_rev.is_effective_reverse() {
                self.activate_boot_menu_handover(now_ms, &mut out);
            }
        }
        let eco_step = self.eco.tick(now_ms);
        self.apply_eco_step(eco_step, now_ms, &mut out);

        self.evaluate_drm_failover(now_ms, &mut out);
        out
    }

    /// Track peer disconnect with crash-loop classification and Fork A `/run/mzd/healthy` cleanup.
    pub fn on_peer_disconnected(
        &mut self,
        client_id: u64,
        sent_guest_lifecycle: bool,
        sent_utility_cmd: bool,
        remaining_clients: usize,
        now_ms: u64,
    ) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.guest.set_connected_count(remaining_clients);

        let is_primary = self.guest.primary_guest_id() == Some(client_id);
        let crashed_unready_guest = if self.cfg.virtual_cmu_profile {
            if is_primary {
                let was_ready = self.guest.clear_primary_guest();
                self.drm.on_primary_cleared();
                if was_ready {
                    out.healthy_file_state = Some(false);
                    self.flight.record(
                        now_ms,
                        "guest",
                        "primary guest disconnected (cleared healthy)",
                    );
                }
            }
            false
        } else if is_primary {
            let was_ready = self.guest.clear_primary_guest();
            self.drm.on_primary_cleared();
            if was_ready {
                out.healthy_file_state = Some(false);
                self.flight.record(
                    now_ms,
                    "guest",
                    "primary guest disconnected (cleared healthy)",
                );
                false
            } else {
                true
            }
        } else if self.guest.primary_guest_id().is_none()
            && remaining_clients == 0
            && (sent_guest_lifecycle || !sent_utility_cmd)
        {
            self.guest.clear_heartbeat();
            true
        } else {
            false
        };

        if crashed_unready_guest {
            let crashes = self.drm.record_unready_crash();
            self.flight.record(
                now_ms,
                "fault",
                &format!("guest exited before CmdGuestReady (consecutive={crashes})"),
            );
        }

        if is_primary || remaining_clients == 0 || self.guest.owns_backlight_scale(client_id) {
            self.guest.clear_backlight_scale_owner();
            if self.backlight.reset_transient_scale() {
                let eff_pwm = self.effective_lvds_pwm();
                out.desired_pwm = Some(eff_pwm);
                self.flight.record(
                    now_ms,
                    "display",
                    &format!("scale=100% ramp=0ms pwm={eff_pwm} (guest disconnect)"),
                );
            }
        }
        if is_primary || remaining_clients == 0 || self.hud.is_nav_owner_client(client_id) {
            self.hud.clear_for_safety(
                "guest_disconnect",
                &mut self.oem,
                &mut self.hud_tx,
                now_ms,
                &mut self.flight,
                &mut out,
            );
        }

        if self.drm.is_boot_menu_yield_pending()
            && self.guest.primary_guest_id().is_none()
            && remaining_clients == 0
            && !self.dual_rev.is_effective_reverse()
        {
            let _ = self.drm.take_boot_menu_yield_if_ready();
            self.activate_boot_menu_handover(now_ms, &mut out);
        }

        let eco_step = self.eco.tick(now_ms);
        self.apply_eco_step(eco_step, now_ms, &mut out);

        self.evaluate_drm_failover(now_ms, &mut out);
        out
    }

    pub(super) fn set_failover_mode(
        &mut self,
        mode: DrmFailoverMode,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if self.drm.mode == mode {
            return;
        }
        let was_active = self.drm.is_active();
        self.drm.mode = mode;
        let now_active = self.drm.is_active();
        if was_active != now_active {
            out.drm_failover_changed = Some(now_active);
        }
        if now_active {
            self.guest.clear_backlight_scale_owner();
            let _ = self.backlight.reset_transient_scale();
        }
        out.drm_failover_mode = Some(mode);
        out.desired_pwm = Some(self.effective_lvds_pwm());
        out.hal_events.push(self.backlight.to_hal_event(now_active));
        self.flight.record(
            now_ms,
            "drm",
            &format!("failover_mode={mode:?} active={now_active}"),
        );
    }

    pub(super) fn evict_primary_guest(
        &mut self,
        reason: &str,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let own_pid = unsafe { libc::getpid() };
        if let Some(pid) = self.guest.primary_guest_pid() {
            if pid > 1 && pid != own_pid {
                out.evict_guest_pid = Some(pid);
                self.flight.record(
                    now_ms,
                    "watchdog",
                    &format!("evicting guest pid={pid} reason={reason}"),
                );
            } else {
                self.flight.record(
                    now_ms,
                    "watchdog",
                    &format!("skip unsafe kill pid={pid} reason={reason}"),
                );
            }
        } else {
            self.flight.record(
                now_ms,
                "watchdog",
                &format!("evicting guest (no SO_PEERCRED pid) reason={reason}"),
            );
        }
        if self.guest.clear_primary_guest() {
            out.healthy_file_state = Some(false);
        }
        self.guest.clear_backlight_scale_owner();
        let _ = self.backlight.reset_transient_scale();
        self.hud.clear_for_safety(
            "guest_evicted",
            &mut self.oem,
            &mut self.hud_tx,
            now_ms,
            &mut self.flight,
            out,
        );
        self.drm.on_primary_cleared();
    }

    #[inline]
    fn has_active_guest_for_drm(&self) -> bool {
        if self.cfg.virtual_cmu_profile {
            self.guest.primary_guest_id().is_some()
        } else {
            self.guest.connected_count() > 0
        }
    }

    fn evaluate_drm_non_reverse(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        self.drm.yield_deadline_ms = None;
        if self.drm.mode == DrmFailoverMode::ReverseCamera {
            self.drm.guest_drm_yielded = false;
            self.set_failover_mode(DrmFailoverMode::Off, now_ms, out);
        }
        if self.drm.boot_menu_drm_active || self.drm.boot_menu_yield_deadline_ms.is_some() {
            self.drm.boot_prompt_yield_deadline_ms = None;
            return;
        }
        if self.drm.consec_crashes_without_ready >= CRASH_LOOP_BANNER_THRESHOLD
            && self.guest.connected_count() == 0
            && !self.guest.is_ready()
        {
            self.drm.boot_prompt_yield_deadline_ms = None;
            self.set_failover_mode(
                DrmFailoverMode::CrashLoopBanner {
                    crashes: self.drm.consec_crashes_without_ready,
                },
                now_ms,
                out,
            );
            return;
        }

        if !self.is_boot_prompt_eligible() {
            let was_prompting = self.drm.mode == DrmFailoverMode::BootPrompt
                || self.drm.boot_prompt_yield_deadline_ms.is_some();
            self.drm.boot_prompt_yield_deadline_ms = None;
            if was_prompting && self.guest.usb_bundle().is_some() && !self.guest.boot_ui_opt_out() {
                // Preempted by motion or ACC-OFF: dismiss for this insertion so stopping at
                // a red light does not re-pop the prompt until re-inserted.
                self.guest.dismiss_current_bundle();
            }
            if self.drm.mode == DrmFailoverMode::BootPrompt {
                self.drm.guest_drm_yielded = false;
                self.set_failover_mode(DrmFailoverMode::Off, now_ms, out);
            }
            return;
        }

        if self.drm.mode == DrmFailoverMode::BootPrompt {
            return;
        }

        // No Guest connected: host `mzd-boot usb-prompt` directly.
        if !self.has_active_guest_for_drm() {
            self.drm.boot_prompt_yield_deadline_ms = None;
            self.set_failover_mode(DrmFailoverMode::BootPrompt, now_ms, out);
            return;
        }

        // Safe-by-default (`GUEST_CAP_BOOT_UI == 0`) with a ready Guest: request a
        // NON-LETHAL cooperative DRM yield (`500 ms`); NEVER SIGKILL an uncooperative Guest.
        if self.guest.is_ready() {
            if self.drm.guest_drm_yielded {
                self.drm.boot_prompt_yield_deadline_ms = None;
                self.set_failover_mode(DrmFailoverMode::BootPrompt, now_ms, out);
                return;
            }
            match self.drm.boot_prompt_yield_deadline_ms {
                None => {
                    self.drm.boot_prompt_yield_deadline_ms =
                        Some(now_ms.saturating_add(BOOT_PROMPT_YIELD_TIMEOUT_MS));
                    out.hal_events.push(HalEvent::YieldDrmMaster {
                        reason: DrmYieldReason::BootPrompt,
                        deadline_ms: BOOT_PROMPT_YIELD_TIMEOUT_MS as u16,
                    });
                    self.flight.record(
                        now_ms,
                        "drm",
                        "emitted EvtYieldDrmMaster(BootPrompt, 500ms, non-lethal)",
                    );
                }
                Some(deadline) if now_ms >= deadline => {
                    self.drm.boot_prompt_yield_deadline_ms = None;
                    self.guest.dismiss_current_bundle();
                    self.flight.record(
                        now_ms,
                        "drm",
                        "boot_prompt yield timeout (500ms) - non-lethal, keeping guest alive",
                    );
                }
                Some(_) => {}
            }
        }
    }

    fn evaluate_drm_reverse(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        // Reverse has absolute FMVSS 111 priority: preempt any pending/active BootPrompt or
        // pending early-boot menu yield immediately.
        let preempted_boot_prompt = self.drm.mode == DrmFailoverMode::BootPrompt
            || self.drm.boot_prompt_yield_deadline_ms.is_some();
        self.drm.boot_prompt_yield_deadline_ms = None;
        self.drm.boot_menu_yield_deadline_ms = None;
        if preempted_boot_prompt && self.guest.usb_bundle().is_some() {
            self.guest.dismiss_current_bundle();
        }

        // Explicit opt-out (`CAP_REVERSE_RENDER = 1`): true zero DRM interference even across
        // Guest crash/disconnect or Reverse toggles while disconnected. Only an explicit
        // `CmdGuestReady { caps }` with bit 0 clear re-enables automatic `mzdd` Reverse failover.
        if self.guest.reverse_render_opt_out() {
            self.drm.yield_deadline_ms = None;
            if self.drm.mode != DrmFailoverMode::Off {
                self.drm.guest_drm_yielded = false;
                self.set_failover_mode(DrmFailoverMode::Off, now_ms, out);
            }
            return;
        }

        // No Guest connected during Reverse: Layer 1 owns DRM Reverse camera immediately.
        if !self.has_active_guest_for_drm() {
            self.drm.yield_deadline_ms = None;
            self.set_failover_mode(DrmFailoverMode::ReverseCamera, now_ms, out);
            return;
        }

        if self.guest.is_ready() {
            // Safe-by-default (`CAP_REVERSE_RENDER = 0`): request cooperative DRM yield (150 ms)
            // and render `/run/mzd/camera.shm` directly in Layer 1 without killing the Guest.
            if self.drm.mode == DrmFailoverMode::ReverseCamera {
                return;
            }
            // If Guest already yielded DRM master (e.g. for BootPrompt), upgrade immediately!
            if self.drm.mode == DrmFailoverMode::BootPrompt || self.drm.guest_drm_yielded {
                self.drm.yield_deadline_ms = None;
                self.drm.guest_drm_yielded = true;
                self.set_failover_mode(DrmFailoverMode::ReverseCamera, now_ms, out);
                return;
            }
            match self.drm.yield_deadline_ms {
                None => {
                    self.drm.yield_deadline_ms = Some(now_ms.saturating_add(DRM_YIELD_TIMEOUT_MS));
                    out.hal_events.push(HalEvent::YieldDrmMaster {
                        reason: DrmYieldReason::Reverse,
                        deadline_ms: DRM_YIELD_TIMEOUT_MS as u16,
                    });
                    self.flight
                        .record(now_ms, "drm", "emitted EvtYieldDrmMaster(Reverse, 150ms)");
                }
                Some(deadline) if now_ms >= deadline => {
                    self.evict_primary_guest("drm_yield_timeout_150ms", now_ms, out);
                    self.set_failover_mode(DrmFailoverMode::ReverseCamera, now_ms, out);
                }
                Some(_) => {}
            }
            return;
        }

        // Guest is connected but has NOT yet sent `CmdGuestReady`:
        // upgrade CrashLoopBanner / BootPrompt -> ReverseCamera if failover is already active.
        if self.drm.mode != DrmFailoverMode::Off {
            self.set_failover_mode(DrmFailoverMode::ReverseCamera, now_ms, out);
        }
    }

    pub(super) fn evaluate_drm_failover(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        if !self.dual_rev.is_effective_reverse() {
            self.evaluate_drm_non_reverse(now_ms, out);
        } else {
            self.evaluate_drm_reverse(now_ms, out);
        }
    }
}
