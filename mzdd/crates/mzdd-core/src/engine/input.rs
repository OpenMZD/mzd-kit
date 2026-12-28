// SPDX-License-Identifier: GPL-3.0-or-later
//! Layer-1 input interception (SWC volume/mute, early-boot BACK, wake-on-input, BootPrompt keys).

use super::state::MzdCoreEngine;
use super::types::{DrmFailoverMode, EngineStepOutput};
use mzd_protocol::{
    AudioStream, CarKey, HalEvent, InputKind, InputPhase, MzdInputEvent, RotaryId,
    VolumeEventOrigin, INPUT_FLAG_REVERSE_ACTIVE, INPUT_FLAG_STEALTH_DARK,
    INPUT_FLAG_WAKE_CONSUMED,
};

impl MzdCoreEngine {
    fn handle_swc_volume_key(&mut self, key: CarKey, now_ms: u64, out: &mut EngineStepOutput) {
        if key == CarKey::SwcMute {
            self.audio.touch_sticky_latch(now_ms);
            let next_mute = !self.audio.is_music_muted();
            out.bus_tx.extend(self.audio.set_mute(next_mute));
            out.audio_hw = Some(self.audio.hw_target());
            out.persistence.hw_prefs = true;
            out.hal_events.push(self.audio.to_hal_event(now_ms));
            // Mute is music-only: always display Media while preserving latched_stream!
            out.hal_events
                .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                    AudioStream::Media,
                    now_ms,
                    true,
                    VolumeEventOrigin::UserMute,
                )));
        } else if matches!(key, CarKey::SwcVolUp | CarKey::SwcVolDown) {
            let delta = if key == CarKey::SwcVolUp { 1 } else { -1 };
            let target = self.audio.latched_stream(now_ms);
            out.bus_tx.extend(self.audio.adjust_volume(delta, now_ms));
            self.sync_prompt_volumes_to_bus(now_ms, out);
            out.audio_hw = Some(self.audio.hw_target());
            out.persistence.hw_prefs = true;
            out.hal_events.push(self.audio.to_hal_event(now_ms));
            out.hal_events
                .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                    target,
                    now_ms,
                    true,
                    VolumeEventOrigin::UserSwc,
                )));
        }
    }

    /// Returns `true` when Layer 1 consumed the button event and it must NOT reach `/run/mzd/input.sock`.
    fn handle_button_input(
        &mut self,
        ev: &mut MzdInputEvent,
        rev: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> bool {
        let Ok(key) = CarKey::try_from(ev.code) else {
            return false;
        };
        let pressed = ev.phase == InputPhase::Down as u8;
        if self
            .early_boot_back
            .on_key(key, pressed, now_ms, rev, self.telem.speed_kph_x10())
        {
            self.flight.record(
                now_ms,
                "boot",
                "early-boot BACK held (1.2s) -> mzd-boot menu",
            );
            self.request_or_arm_boot_menu(now_ms, out);
            return true;
        }
        if ev.is_l1_volume_control() {
            if self.power.is_stealth_dark() && !rev {
                // Suppress SWC mute/volume adjustments and hw-prefs writes during
                // stealth-dark Door-Open Pre-Wake (audio is stealth-muted).
                return true;
            }
            if pressed {
                self.handle_swc_volume_key(key, now_ms, out);
            }
            // Layer 1 consumes hardware volume/mute controls completely below the API;
            // NEVER emit them raw on `/run/mzd/input.sock`.
            return true;
        }
        if pressed && self.backlight.on_user_input("key", now_ms) {
            ev.flags |= INPUT_FLAG_WAKE_CONSUMED;
            out.desired_pwm = Some(self.effective_lvds_pwm());
            out.hal_events
                .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
        }
        if self.drm.mode() == DrmFailoverMode::BootPrompt {
            let token = match (key, pressed) {
                (CarKey::CommanderUp, true) => Some(b'u'),
                (CarKey::CommanderDown, true) => Some(b'd'),
                (CarKey::CommanderLeft, true) => Some(b'l'),
                (CarKey::CommanderRight, true) => Some(b'r'),
                (CarKey::CommanderPush, true) => Some(b'p'),
                (CarKey::CommanderPush, false) => Some(b'o'),
                (CarKey::Back, true) => Some(b'b'),
                _ => None,
            };
            if let Some(tok) = token {
                out.boot_prompt_keys.push(tok);
            }
            // Consume non-volume buttons while hosted BootPrompt owns the display.
            return true;
        }
        false
    }

    /// Returns `true` when Layer 1 consumed the rotary event and it must NOT reach `/run/mzd/input.sock`.
    fn handle_rotary_input(
        &mut self,
        ev: &mut MzdInputEvent,
        rev: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> bool {
        if ev.is_l1_volume_control() {
            if self.power.is_stealth_dark() && !rev {
                // Suppress volume-knob detents and hw-prefs writes during stealth-dark
                // Door-Open Pre-Wake (audio is stealth-muted).
                return true;
            }
            let target = self.audio.latched_stream(now_ms);
            out.bus_tx
                .extend(self.audio.adjust_volume(i32::from(ev.x), now_ms));
            self.sync_prompt_volumes_to_bus(now_ms, out);
            out.audio_hw = Some(self.audio.hw_target());
            out.persistence.hw_prefs = true;
            out.hal_events.push(self.audio.to_hal_event(now_ms));
            out.hal_events
                .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                    target,
                    now_ms,
                    true,
                    VolumeEventOrigin::UserKnob,
                )));
            // Layer 1 consumes volume knob detents completely below the API;
            // NEVER emit them raw on `/run/mzd/input.sock`.
            return true;
        }
        if self.backlight.on_user_input("commander", now_ms) {
            ev.flags |= INPUT_FLAG_WAKE_CONSUMED;
            out.desired_pwm = Some(self.effective_lvds_pwm());
            out.hal_events
                .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
        }
        if self.drm.mode() == DrmFailoverMode::BootPrompt {
            if ev.code == RotaryId::Commander as u8 && ev.x != 0 {
                let tok = if ev.x > 0 { b'+' } else { b'-' };
                let steps = usize::from(ev.x.unsigned_abs().min(16));
                for _ in 0..steps {
                    out.boot_prompt_keys.push(tok);
                }
            }
            return true;
        }
        false
    }

    pub fn process_input(
        &mut self,
        mut ev: MzdInputEvent,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        self.guest.record_first_commander_rx(
            &ev,
            now_ms,
            self.power.is_stealth_dark(),
            self.backlight.is_screen_off(),
            &mut self.flight,
            out,
        );

        let rev = self.dual_rev.is_effective_reverse();
        if rev {
            ev.flags |= INPUT_FLAG_REVERSE_ACTIVE;
        }
        if self.power.is_stealth_dark() && !rev {
            ev.flags |= INPUT_FLAG_STEALTH_DARK;
        }

        let consumed = match InputKind::try_from(ev.kind) {
            Ok(InputKind::Button) => self.handle_button_input(&mut ev, rev, now_ms, out),
            Ok(InputKind::Rotary) => self.handle_rotary_input(&mut ev, rev, now_ms, out),
            Ok(InputKind::Touch) => {
                if ev.phase == InputPhase::Down as u8
                    && self.backlight.on_user_input("touch", now_ms)
                {
                    ev.flags |= INPUT_FLAG_WAKE_CONSUMED;
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                }
                self.drm.mode() == DrmFailoverMode::BootPrompt
            }
            Err(_) => false,
        };

        if !consumed {
            out.input_events.push(ev);
        }
    }
}
