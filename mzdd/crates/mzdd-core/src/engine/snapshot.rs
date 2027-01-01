// SPDX-License-Identifier: GPL-3.0-or-later
//! Snapshots, `HalHello`, initial event replay, lifecycle interlocks, and hardware prefs export.

use super::state::MzdCoreEngine;
use super::types::{DrmFailoverMode, EngineStepOutput};
use crate::audio::TauMediaInput;
use crate::power::{
    evaluate_lifecycle_interlock, BatteryFlashGate, InterlockInputs, StockBackupStatus,
};
use crate::prefs::HwPrefs;
use mzd_protocol::{
    CameraSignalState, GuestStorageInfo, HalEvent, HalHello, InterlockBlock, MzdFlags,
    StateSnapshot,
};

impl MzdCoreEngine {
    /// Snapshot current single-owner display & audio HW policies for atomic persistence.
    pub fn export_hw_prefs(&self) -> HwPrefs {
        let hud_prefs = self.oem.settings.persisted_hud_prefs();
        let mut prefs = HwPrefs {
            night_mode: self.backlight.night_policy(),
            day_pct: self.backlight.day_percent(),
            night_pct: self.backlight.night_percent(),
            night_trim_step: self.backlight.night_trim_step(),
            screen_off_timeout_s: self.backlight.auto_off_timeout_s(),
            wake_for_nav: self.backlight.wake_for_nav(),
            media_vol: self.audio.media_volume(),
            nav_vol: self.audio.nav_volume(),
            call_vol: self.audio.call_volume(),
            music_muted: self.audio.is_music_muted(),
            camera_ever_detected: self.cam.ever_detected(),
            hud_equipped: self.hud.equipped(),
            ieloop_equipped: self.telem.ieloop_equipped(),
            hud_active: hud_prefs.active,
            hud_auto_brightness: hud_prefs.auto_brightness,
            hud_brightness: hud_prefs.brightness,
            hud_calibration: hud_prefs.calibration,
            hud_height: hud_prefs.height,
            hd_radio: self.hd_radio.is_on(),
            eq: self.audio.eq_values().clone(),
        };
        prefs.sanitize(self.audio.max_volume());
        prefs
    }

    pub fn build_hello(&self) -> HalHello {
        HalHello {
            board_id: self.cfg.board_id.clone(),
            display: [800, 480],
            has_backup_camera: self.cfg.hw.has_backup_camera,
            has_carplay: true,
            has_aux: true,
            has_tuner: !self.tuner.bus_tx_enabled || self.live_fm_enabled(),
            has_hud: self.hud.has_hud_hello(self.oem.policy.hud_support),
            hud_support: self.oem.policy.hud_support,
            hud_live_tx_enabled: self.oem.policy.hud_live_tx,
            bose_amp: self.audio.is_bose(),
            max_volume: self.audio.max_volume(),
            region: self.cfg.region,
            boot1_bytes: self.cfg.boot1_bytes,
            verified_eq_mask: self.audio.verified_eq_mask(),
            verified_bcm_mask: self.oem.verified_bcm_mask(),
            audio_eq: self.audio.eq_descriptors(),
            vehicle_settings: self.oem.setting_descriptors(),
            guest_storage: GuestStorageInfo {
                path: self.cfg.guest_storage_path.clone(),
                backing: self.cfg.guest_storage_backing,
                quota_bytes: self.cfg.guest_storage_quota_bytes,
            },
        }
    }

    pub fn initial_events(&self, now_ms: u64) -> Vec<HalEvent> {
        let mut events = vec![
            self.power.to_hal_event(now_ms),
            self.backlight.to_hal_event(self.is_drm_failover_active()),
            self.audio_event(now_ms),
            HalEvent::Reverse {
                engaged: self.dual_rev.is_effective_reverse(),
                source: self.dual_rev.primary_source(),
            },
            self.cam.to_hal_event(),
            self.vehicle_event(),
            self.tuner.to_hal_event(),
            self.bluetooth_event(),
            self.lifecycle_event(now_ms),
        ];
        events.extend(self.time_sources.replay_events());
        if let Some(bundle) = self.guest.usb_bundle() {
            events.push(HalEvent::UsbBundleReady(bundle.clone()));
        }
        self.telem.push_initial_events(&mut events);
        events.extend(self.oem.initial_setting_events());
        events
    }

    fn snapshot_flags(&self, now_ms: u64) -> u32 {
        let mut flags = MzdFlags::HAS_DISPLAY_POWER_MODE | MzdFlags::HAS_AUDIO_OUTPUT_READY;
        let bits = [
            (self.dual_rev.is_gpio_reverse(), MzdFlags::REVERSE_GPIO),
            (self.dual_rev.is_vip_reverse(), MzdFlags::REVERSE_VIP),
            (
                self.dual_rev.is_effective_reverse(),
                MzdFlags::REVERSE_ACTIVE,
            ),
            (self.power.acc_on(), MzdFlags::ACC_ON),
            (self.power.is_stealth_dark(), MzdFlags::STEALTH_DARK),
            (self.backlight.effective_night_mode(), MzdFlags::NIGHT_MODE),
            (self.backlight.is_screen_off(), MzdFlags::SCREEN_OFF),
            (self.audio.is_muted_for_state(), MzdFlags::MUTED),
            (self.audio.is_bose(), MzdFlags::BOSE_AMP),
            (self.is_drm_failover_active(), MzdFlags::DRM_FAILOVER),
            (self.power.is_prewake_active(), MzdFlags::PREWAKE_ACTIVE),
            (self.power.is_quiescing(), MzdFlags::QUIESCING),
            (self.guest.hal_ready(), MzdFlags::HAL_READY),
            (self.telem.parking_brake(), MzdFlags::PARKING_BRAKE),
            (self.audio.is_ducked(), MzdFlags::DUCKED),
            (
                self.cam.signal() == CameraSignalState::Locked,
                MzdFlags::CAMERA_LOCKED,
            ),
            (self.guest.is_ready(), MzdFlags::GUEST_READY),
            (
                self.bt.is_pairing_active_or_pending(),
                MzdFlags::BT_PAIRING_ACTIVE,
            ),
            (
                matches!(self.drm.mode(), DrmFailoverMode::CrashLoopBanner { .. }),
                MzdFlags::CRASH_RECOVERY,
            ),
            (
                self.power.is_power_hold_active(),
                MzdFlags::POWER_HOLD_ACTIVE,
            ),
            (self.power.is_battery_fresh(now_ms), MzdFlags::BATTERY_FRESH),
            (self.cfg.boot.live_usb, MzdFlags::LIVE_USB),
            (self.is_audio_output_ready(), MzdFlags::AUDIO_OUTPUT_READY),
        ];
        for (active, bit) in bits {
            if active {
                flags |= bit;
            }
        }
        flags |= match self.audio.tau_gate.media_input() {
            TauMediaInput::CmuMedia => 0,
            TauMediaInput::Tuner { .. } => MzdFlags::MEDIA_SOURCE_TUNER,
            TauMediaInput::Disc => MzdFlags::MEDIA_SOURCE_DISC,
            TauMediaInput::Aux => MzdFlags::MEDIA_SOURCE_AUX,
        };
        if self.aux_jack.is_connected() {
            flags |= MzdFlags::AUX_CONNECTED;
        }
        flags
    }

    pub fn snapshot(&self, now_ms: u64) -> StateSnapshot {
        let latched = self.audio.latched_stream(now_ms);
        StateSnapshot {
            magic: mzd_protocol::MZD_STATE_MAGIC,
            version: mzd_protocol::MZD_STATE_VERSION,
            size_bytes: mzd_protocol::MZD_STATE_SIZE,
            seq: 0,
            flags: self.snapshot_flags(now_ms),
            mono_ms: now_ms,
            battery_mv: self.power.battery_mv().unwrap_or(0),
            speed_kph_x10: self.telem.speed_kph_x10(),
            steering_deg_x10: self.telem.steering_deg_x10(),
            backlight_pct: self.backlight.backlight_pct(),
            scrim_alpha: self.backlight.scrim_alpha(),
            volume: self.audio.stream_volume(latched),
            max_volume: self.audio.max_volume(),
            active_stream: self.audio.active_stream() as u8,
            gear: self.telem.gear() as u8,
            ignition: self.power.ignition as u8,
            camera_sig_state: self.cam.signal() as u8,
            boot_phase: self.guest.boot_phase(),
            power_phase: self.power.power_phase() as u8,
            display_power_mode: self.power.display_power_mode() as u8,
            _reserved: [0; 23],
        }
    }

    pub(super) fn vehicle_event(&self) -> HalEvent {
        self.telem.vehicle_event(
            self.backlight.effective_night_mode(),
            self.backlight.dimmer_level(),
        )
    }

    /// Authoritative Layer-1 external audio sink (TAU / vehicle speakers) readiness.
    ///
    /// `true` strictly when display power is `Awake` (absorbing `< 3 s` starter-crank
    /// `AccOffDebounce` ride-through) AND a physical TAU has confirmed online during the
    /// current awake session (or `mzd-vm` simulates a connected TAU).
    #[inline]
    pub fn is_audio_output_ready(&self) -> bool {
        self.power.display_power_mode().is_awake() && self.audio.tau_gate.is_session_ready()
    }

    pub(super) fn audio_event(&self, now_ms: u64) -> HalEvent {
        self.audio
            .to_hal_event(now_ms, self.is_audio_output_ready())
    }

    pub(super) fn note_audio_output_ready_edge(&mut self, now_ms: u64) -> bool {
        if !self.power.display_power_mode().is_awake() {
            self.audio.tau_gate.clear_session_ready();
        }
        let now_ready = self.is_audio_output_ready();
        if now_ready != self.audio_sync.last_emitted_output_ready() {
            self.audio_sync.set_last_emitted_output_ready(now_ready);
            self.flight.record(
                now_ms,
                "audio",
                &format!(
                    "audio_output_ready={now_ready} display_mode={:?} tau_session_ready={}",
                    self.power.display_power_mode(),
                    self.audio.tau_gate.is_session_ready(),
                ),
            );
            return true;
        }
        false
    }

    pub(super) fn sync_audio_output_ready(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        if self.note_audio_output_ready_edge(now_ms) {
            out.hal_events.push(self.audio_event(now_ms));
        }
    }

    pub(super) fn bluetooth_event(&self) -> HalEvent {
        self.bt.to_hal_event()
    }

    pub(super) fn interlock_inputs(&self, now_ms: u64) -> InterlockInputs {
        let vip_alive = self.telem.is_vip_alive(now_ms);
        let battery_safe = self.power.is_battery_fresh_and_safe(now_ms)
            || (self.cfg.allow_sim_inject
                && self
                    .power
                    .battery_mv()
                    .is_some_and(|mv| mv >= crate::power::MIN_SAFE_BATTERY_MV));
        InterlockInputs {
            reverse_active: self.dual_rev.is_effective_reverse(),
            acc_on: self.power.acc_on(),
            safe_shutdown: self.power.safe_shutdown(),
            vip_alive,
            speed_kph_x10: self.telem.speed_kph_x10(),
            battery_gate: if battery_safe {
                BatteryFlashGate::Safe
            } else {
                BatteryFlashGate::Insufficient
            },
            stock_backup: if self.cfg.stock_backup_verified {
                StockBackupStatus::Verified
            } else {
                StockBackupStatus::Unverified
            },
        }
    }

    /// True when Two-Stage `/dev/mmcblk0p4` flash actions (`CmdUninstall`, `CmdUsbUpdate(Install)`,
    /// `CmdUsbUpdate(ApplyStaged)`) can execute on this boot (`!live_usb` and
    /// `two_stage_installed != Some(false)`).
    pub fn can_two_stage_flash(&self) -> bool {
        !self.cfg.boot.live_usb && self.cfg.boot.two_stage_installed.unwrap_or(true)
    }

    /// Evaluate the full flash-write safety interlock (`Reverse`, `ACC_ON`, live VIP, `speed == 0`,
    /// `>= 11.0 V` battery, verified stock backup) at `now_ms`.
    pub fn flash_interlock_block(&self, now_ms: u64) -> mzd_protocol::InterlockBlock {
        crate::power::evaluate_lifecycle_interlock(self.interlock_inputs(now_ms), true)
    }

    /// True if `mzd-boot usb-prompt` may offer the Install Fast-Boot option for the active bundle.
    pub fn can_install_active_bundle(&self) -> bool {
        self.can_two_stage_flash()
            && self.cfg.stock_backup_verified
            && self.guest.usb_bundle().is_some_and(|b| b.can_install)
    }

    pub(super) fn is_boot_prompt_eligible(&self) -> bool {
        if self.dual_rev.is_effective_reverse()
            || !self.power.acc_on()
            || self.power.is_quiescing()
            || self.power.is_safe_shutdown_seen()
            || self.power.is_stealth_dark()
            || self.telem.speed_kph_x10() > 0
        {
            return false;
        }
        self.guest.is_boot_prompt_eligible_for_bundle()
    }

    pub(super) fn can_reboot_stock_available(&self) -> bool {
        self.cfg.boot.can_reboot_stock || self.cfg.stock_backup_verified || self.cfg.boot.live_usb
    }

    pub(super) fn reboot_stock_interlock(&self, now_ms: u64) -> InterlockBlock {
        let mut inp = self.interlock_inputs(now_ms);
        inp.stock_backup = if self.can_reboot_stock_available() {
            StockBackupStatus::Verified
        } else {
            StockBackupStatus::Unverified
        };
        evaluate_lifecycle_interlock(inp, false)
    }

    pub(super) fn lifecycle_event(&self, now_ms: u64) -> HalEvent {
        let inp = self.interlock_inputs(now_ms);
        let reboot_block = self.reboot_stock_interlock(now_ms);
        let flash_block = evaluate_lifecycle_interlock(inp, true);
        let block = if reboot_block != InterlockBlock::None {
            reboot_block
        } else {
            flash_block
        };
        HalEvent::Lifecycle {
            storage: self.cfg.guest_storage_backing,
            can_reboot_stock: self.can_reboot_stock_available()
                && reboot_block == InterlockBlock::None,
            can_uninstall: self.can_two_stage_flash() && flash_block == InterlockBlock::None,
            usb_update_ready: self.guest.usb_bundle().is_some(),
            first_boot_notice: false,
            interlock_block: block,
        }
    }
}
