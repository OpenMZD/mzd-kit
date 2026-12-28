// SPDX-License-Identifier: GPL-3.0-or-later
//! VIP RX ingestion (`on_rx`) for [`VehicleSettingsController`]: dynamic discovery, door-lock
//! AT6 > AT5 > MT precedence, unit inhibit gating, and HUD readback hydration.

use super::codec::{
    decode_bool_1_2, decode_door_lock_wire, decode_setting_wire, is_status_supported,
};
use super::controller::VehicleSettingsController;
use super::{DoorLockVariant, VehicleSettingsStep};
use crate::bus::VehicleSettingsBusDelta;
use mzd_protocol::{VehicleSettingKey, VehicleSettingValue};

impl VehicleSettingsController {
    fn ingest_ecu_status_byte(
        &mut self,
        key: VehicleSettingKey,
        raw: u8,
        now_ms: u64,
        out: &mut VehicleSettingsStep,
    ) {
        if !is_status_supported(raw) {
            return;
        }
        self.promote_key(key, out);
        if let Some(val) = decode_setting_wire(key, raw, self.door_lock_variant) {
            self.record_rx_value(key, val, now_ms, out);
        }
    }

    fn apply_door_lock_rx(
        &mut self,
        delta: &VehicleSettingsBusDelta,
        now_ms: u64,
        out: &mut VehicleSettingsStep,
    ) {
        if delta.rbcm_at6_door_lock.is_none()
            && delta.rbcm_at5_door_lock.is_none()
            && delta.rbcm_mt_door_lock.is_none()
        {
            return;
        }
        let chosen = if let Some(raw) = delta.rbcm_at6_door_lock.filter(|&r| is_status_supported(r))
        {
            Some((DoorLockVariant::At6, raw))
        } else if let Some(raw) = delta.rbcm_at5_door_lock.filter(|&r| is_status_supported(r)) {
            Some((DoorLockVariant::At5, raw))
        } else {
            delta
                .rbcm_mt_door_lock
                .filter(|&r| is_status_supported(r))
                .map(|raw| (DoorLockVariant::Mt, raw))
        };
        if let Some((variant, raw)) = chosen {
            self.door_lock_variant = Some(variant);
            self.promote_key(VehicleSettingKey::DoorLockMode, out);
            if let Some(mode) = decode_door_lock_wire(variant, raw) {
                self.record_rx_value(
                    VehicleSettingKey::DoorLockMode,
                    VehicleSettingValue::Int(mode),
                    now_ms,
                    out,
                );
            }
        }
    }

    fn apply_standard_ecu_rx(
        &mut self,
        delta: &VehicleSettingsBusDelta,
        now_ms: u64,
        out: &mut VehicleSettingsStep,
    ) {
        let ecu_fields: [(VehicleSettingKey, Option<u8>); 22] = [
            (
                VehicleSettingKey::InteriorLightTimeoutSec,
                delta.rbcm_int_light_timeout,
            ),
            (
                VehicleSettingKey::InteriorLightDoorOpenMin,
                delta.rbcm_int_light_door_open,
            ),
            (
                VehicleSettingKey::HeadlightOffTimerSec,
                delta.rbcm_headlight_off_timer,
            ),
            (
                VehicleSettingKey::ThreeBlinkTurnSignal,
                delta.rbcm_three_blink,
            ),
            (VehicleSettingKey::RainSensingWipers, delta.rbcm_rain_wipers),
            (
                VehicleSettingKey::AutoHeadlightSensitivity,
                delta.rbcm_auto_headlight_sens,
            ),
            (VehicleSettingKey::DrlEnabled, delta.rbcm_drl_enabled),
            (
                VehicleSettingKey::ComingHomeLightSec,
                delta.rbcm_coming_home_light,
            ),
            (
                VehicleSettingKey::LeavingHomeLight,
                delta.rbcm_leaving_home_light,
            ),
            (VehicleSettingKey::WalkAwayLock, delta.ssu_walk_away_lock),
            (
                VehicleSettingKey::AutoRelockTimeSec,
                delta.ssu_auto_relock_time,
            ),
            (
                VehicleSettingKey::KeylessUnlockMode,
                delta.ssu_keyless_unlock_mode,
            ),
            (
                VehicleSettingKey::KeylessBeepVolume,
                delta.ssu_keyless_beep_vol,
            ),
            (
                VehicleSettingKey::HeadlightOnWarningVol,
                delta.hec_headlight_on_warn_vol,
            ),
            (
                VehicleSettingKey::LdwsAlertSound,
                delta.hec_ldws_alert_sound,
            ),
            (
                VehicleSettingKey::TurnSignalVolume,
                delta.hec_turn_signal_vol,
            ),
            (VehicleSettingKey::LdwsVolume, delta.hec_ldws_vol),
            (VehicleSettingKey::BsmVolume, delta.hec_bsm_vol),
            (VehicleSettingKey::FuelTripASync, delta.hec_fuel_trip_a_sync),
            (VehicleSettingKey::AfsEnabled, delta.hec_afs_enabled),
            (VehicleSettingKey::BsmEnabled, delta.hec_bsm_enabled),
            (VehicleSettingKey::HighBeamControl, delta.fsc_hbc_enabled),
        ];
        for (key, raw_opt) in ecu_fields {
            if let Some(raw) = raw_opt {
                self.ingest_ecu_status_byte(key, raw, now_ms, out);
            }
        }
    }

    fn apply_unit_pair_rx(
        &mut self,
        key: VehicleSettingKey,
        actl: Option<u8>,
        cfg: Option<u8>,
        now_ms: u64,
        out: &mut VehicleSettingsStep,
    ) {
        if actl.is_none() && cfg.is_none() {
            return;
        }
        let (stored_actl, stored_cfg) = match key {
            VehicleSettingKey::DistanceUnitMiles => {
                if let Some(a) = actl {
                    self.dist_unit_actl = Some(a);
                }
                if let Some(c) = cfg {
                    self.last_dist_unit_cfg = Some(c);
                }
                (self.dist_unit_actl, self.last_dist_unit_cfg)
            }
            VehicleSettingKey::TempUnitFahrenheit => {
                if let Some(a) = actl {
                    self.temp_unit_actl = Some(a);
                }
                if let Some(c) = cfg {
                    self.last_temp_unit_cfg = Some(c);
                }
                (self.temp_unit_actl, self.last_temp_unit_cfg)
            }
            _ => return,
        };
        if stored_actl == Some(1) || stored_cfg == Some(0) {
            if self.remove_key(key) {
                out.hello_changed = true;
            }
        } else if let Some(c @ (1 | 2)) = stored_cfg {
            self.promote_key(key, out);
            if let Some(val) = decode_bool_1_2(c) {
                self.record_rx_value(key, val, now_ms, out);
            }
        }
    }

    fn apply_hud_rx(
        &mut self,
        delta: &VehicleSettingsBusDelta,
        now_ms: u64,
        out: &mut VehicleSettingsStep,
    ) {
        if let Some(active) = delta.hud_active {
            self.last_hud_active = Some(active);
        }
        if let Some(raw) = delta.hud_height_raw {
            self.last_hud_height_raw = Some(raw);
        }
        if let Some(raw) = delta.hud_brightness_raw {
            self.last_hud_brightness_raw = Some(raw);
        }
        if let Some(raw) = delta.hud_calibration_raw {
            self.last_hud_calibration_raw = Some(raw);
        }
        if let Some(raw) = delta.hud_auto_brightness_raw {
            self.last_hud_auto_brightness_raw = Some(raw);
        }
        let mut resync_hud = false;
        if let Some(t) = delta.hud_type {
            if self.hud_type != Some(t) {
                self.hud_type = Some(t);
                resync_hud = true;
            }
        }
        if let Some(rot) = delta.hud_rotation_raw {
            self.last_hud_rotation_raw = Some(rot);
            if (1..=6).contains(&rot) && !self.hud_rotation_nonzero_seen {
                self.hud_rotation_nonzero_seen = true;
                resync_hud = true;
            }
        }
        if resync_hud && self.hud_equipped {
            let hud_step = self.sync_hud_equipment(true, self.hud_type, self.hud_live_tx, now_ms);
            out.hello_changed |= hud_step.hello_changed;
            out.newly_discovered.extend(hud_step.newly_discovered);
            out.events.extend(hud_step.events);
        }
        if !self.hud_equipped {
            return;
        }
        if let Some(active) = delta.hud_active {
            self.record_rx_value(
                VehicleSettingKey::HudActive,
                VehicleSettingValue::Bool(active),
                now_ms,
                out,
            );
        }
        let raw_pairs: [(VehicleSettingKey, Option<u8>, bool); 5] = [
            (VehicleSettingKey::HudHeight, delta.hud_height_raw, true),
            (
                VehicleSettingKey::HudBrightness,
                delta.hud_brightness_raw,
                true,
            ),
            (
                VehicleSettingKey::HudCalibration,
                delta.hud_calibration_raw,
                true,
            ),
            (
                VehicleSettingKey::HudAutoBrightness,
                delta.hud_auto_brightness_raw,
                true,
            ),
            (
                VehicleSettingKey::HudTilt,
                delta.hud_rotation_raw,
                self.has_spec(VehicleSettingKey::HudTilt),
            ),
        ];
        for (key, raw_opt, enabled) in raw_pairs {
            if !enabled {
                continue;
            }
            if let Some(raw) = raw_opt {
                if let Some(val) = decode_setting_wire(key, raw, None) {
                    self.record_rx_value(key, val, now_ms, out);
                }
            }
        }
    }

    /// Process a VIP RX [`VehicleSettingsBusDelta`] frame with strict `1..=254` availability
    /// discovery, `DoorLockMode` AT6 > AT5 > MT precedence, unit inhibit gating, and `450 ms`
    /// echo suppression.
    pub fn on_rx(&mut self, delta: &VehicleSettingsBusDelta, now_ms: u64) -> VehicleSettingsStep {
        let mut out = VehicleSettingsStep::default();
        self.apply_door_lock_rx(delta, now_ms, &mut out);
        self.apply_standard_ecu_rx(delta, now_ms, &mut out);
        self.apply_unit_pair_rx(
            VehicleSettingKey::DistanceUnitMiles,
            delta.dist_unit_actl,
            delta.dist_unit_cfg,
            now_ms,
            &mut out,
        );
        self.apply_unit_pair_rx(
            VehicleSettingKey::TempUnitFahrenheit,
            delta.temp_unit_actl,
            delta.temp_unit_cfg,
            now_ms,
            &mut out,
        );
        self.apply_hud_rx(delta, now_ms, &mut out);
        out
    }
}
