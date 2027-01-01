// SPDX-License-Identifier: GPL-3.0-or-later
//! Periodic engine `tick()` orchestration delegating cleanly to each owning subsystem.

use super::state::MzdCoreEngine;
use super::types::EngineStepOutput;
use crate::audio::TauMediaInput;

impl MzdCoreEngine {
    pub fn tick(&mut self, now_ms: u64) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();

        if let Some(latched) = self.vip_debouncer.tick(now_ms) {
            self.dual_rev.set_vip(latched);
            self.sync_reverse_change(now_ms, &mut out);
        }

        let bl_tick = self.backlight.tick_detailed(now_ms);
        if bl_tick.pwm_changed {
            out.desired_pwm = Some(self.effective_lvds_pwm());
        }
        if bl_tick.display_event_changed {
            out.hal_events
                .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
        }
        self.power
            .poll_quiesce_fade(!self.backlight.is_power_sleep_busy());

        self.bt
            .tick(now_ms, &mut self.coex, &mut self.flight, &mut out);

        let rev = self.dual_rev.is_effective_reverse();
        self.tick_power(now_ms, rev, &mut out);
        self.tick_tau_audio(now_ms, &mut out);
        let before = self.audio.tau_gate.media_input();
        self.sync_disc(now_ms, &mut out);
        self.sync_radio_search(now_ms, &mut out);
        self.sync_hd_radio(now_ms, &mut out);
        let is_aux = self.audio.tau_gate.media_input() == TauMediaInput::Aux;
        if self.aux_jack.is_unplugged_now(now_ms) && is_aux {
            self.release_media_source(now_ms);
        }

        out.state_changed |= self.audio.tau_gate.media_input() != before;
        self.sync_camera_power(now_ms, &mut out);

        let speed_x10 = self.telem.speed_kph_x10();
        if self.early_boot_back.tick(now_ms, rev, speed_x10) {
            self.flight.record(
                now_ms,
                "boot",
                "early-boot BACK held (1.2s) -> mzd-boot menu",
            );
            self.request_or_arm_boot_menu(now_ms, &mut out);
        }

        if self
            .drm
            .poll_boot_menu_yield_timeout(now_ms, rev, speed_x10)
        {
            self.evict_primary_guest("boot_menu_drm_yield_timeout_150ms", now_ms, &mut out);
            self.activate_boot_menu_handover(now_ms, &mut out);
        }

        let eco_step = self.eco.tick(now_ms);
        self.apply_eco_step(eco_step, now_ms, &mut out);
        self.telem.flush_pending_dynamics(now_ms, &mut out);
        self.warnings.tick(now_ms, &mut self.flight, &mut out);

        self.evaluate_drm_failover(now_ms, &mut out);
        out
    }
}
