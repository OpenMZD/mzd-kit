// SPDX-License-Identifier: GPL-3.0-or-later
//! Stateful fail-closed [`VehicleSettingsController`]: dynamic trim discovery, per-trim bounds,
//! safety interlocks, and `450 ms` per-key BCM TX echo suppression.

use super::codec::{
    decode_setting_wire, encode_setting_tx, hud_brightness_pct_to_step, make_ctrl3_cmd,
};
use super::{
    DoorLockVariant, SettingWriteContext, VehicleSettingsStep, MSG_HUD_SETTINGS_TX,
    SETTING_TX_SETTLE_MS,
};
use crate::bus::HwBusCommand;
use mzd_protocol::{
    AckStatus, CapabilitySupport, HalEvent, VehicleSettingDescriptor, VehicleSettingKey,
    VehicleSettingValue,
};
use std::collections::BTreeMap;

const HUD_BASE_KEYS: [VehicleSettingKey; 5] = [
    VehicleSettingKey::HudHeight,
    VehicleSettingKey::HudBrightness,
    VehicleSettingKey::HudActive,
    VehicleSettingKey::HudAutoBrightness,
    VehicleSettingKey::HudCalibration,
];

const HUD_ALL_KEYS: [VehicleSettingKey; 6] = [
    VehicleSettingKey::HudHeight,
    VehicleSettingKey::HudBrightness,
    VehicleSettingKey::HudTilt,
    VehicleSettingKey::HudActive,
    VehicleSettingKey::HudAutoBrightness,
    VehicleSettingKey::HudCalibration,
];

/// Stateful fail-closed Vehicle Settings controller shared by [`crate::engine::MzdCoreEngine`].
#[derive(Debug, Clone)]
pub struct VehicleSettingsController {
    specs: BTreeMap<VehicleSettingKey, VehicleSettingDescriptor>,
    values: BTreeMap<VehicleSettingKey, VehicleSettingValue>,
    pending_tx: BTreeMap<VehicleSettingKey, (VehicleSettingValue, u64)>,
    pub(super) door_lock_variant: Option<DoorLockVariant>,
    pub(super) dist_unit_actl: Option<u8>,
    pub(super) temp_unit_actl: Option<u8>,
    pub(super) last_dist_unit_cfg: Option<u8>,
    pub(super) last_temp_unit_cfg: Option<u8>,
    pub(super) hud_equipped: bool,
    pub(super) hud_type: Option<u8>,
    pub(super) hud_rotation_nonzero_seen: bool,
    pub(super) last_hud_active: Option<bool>,
    pub(super) last_hud_height_raw: Option<u8>,
    pub(super) last_hud_brightness_raw: Option<u8>,
    pub(super) last_hud_calibration_raw: Option<u8>,
    pub(super) last_hud_auto_brightness_raw: Option<u8>,
    pub(super) last_hud_rotation_raw: Option<u8>,
    bcm_live_tx: bool,
    pub(super) hud_live_tx: bool,
}

impl Default for VehicleSettingsController {
    fn default() -> Self {
        Self::new(true, false)
    }
}

impl VehicleSettingsController {
    pub fn new(bcm_live_tx: bool, hud_live_tx: bool) -> Self {
        Self {
            specs: BTreeMap::new(),
            values: BTreeMap::new(),
            pending_tx: BTreeMap::new(),
            door_lock_variant: None,
            dist_unit_actl: None,
            temp_unit_actl: None,
            last_dist_unit_cfg: None,
            last_temp_unit_cfg: None,
            hud_equipped: false,
            hud_type: None,
            hud_rotation_nonzero_seen: false,
            last_hud_active: None,
            last_hud_height_raw: None,
            last_hud_brightness_raw: None,
            last_hud_calibration_raw: None,
            last_hud_auto_brightness_raw: None,
            last_hud_rotation_raw: None,
            bcm_live_tx,
            hud_live_tx,
        }
    }

    pub const fn door_lock_variant(&self) -> Option<DoorLockVariant> {
        self.door_lock_variant
    }

    /// Clear any in-flight TX echo guards (e.g. across ACC power-cycle transitions).
    pub fn clear_pending_tx(&mut self) {
        self.pending_tx.clear();
    }

    /// Update live-TX policy flags (e.g. `bcm_live_tx` kill switch or `hud_live_tx` promotion)
    /// and sync `live_tx` on all existing descriptors. Returns `true` if descriptors changed.
    pub fn sync_policy(&mut self, bcm_live_tx: bool, hud_live_tx: bool) -> bool {
        self.bcm_live_tx = bcm_live_tx;
        self.hud_live_tx = hud_live_tx;
        let mut changed = false;
        for (&key, desc) in &mut self.specs {
            let want = if key.is_hud() {
                bcm_live_tx && hud_live_tx
            } else {
                bcm_live_tx
            };
            if desc.live_tx != want {
                desc.live_tx = want;
                changed = true;
            }
        }
        changed
    }

    fn effective_live_tx(&self, key: VehicleSettingKey) -> bool {
        if key.is_hud() {
            self.bcm_live_tx && self.hud_live_tx
        } else {
            self.bcm_live_tx
        }
    }

    #[inline]
    pub(super) fn has_spec(&self, key: VehicleSettingKey) -> bool {
        self.specs.contains_key(&key)
    }

    pub(super) fn promote_key(&mut self, key: VehicleSettingKey, out: &mut VehicleSettingsStep) {
        let want_live = self.effective_live_tx(key);
        let desc = match (key, self.door_lock_variant) {
            (VehicleSettingKey::DoorLockMode, Some(variant)) => {
                key.verified_descriptor_with_bounds(want_live, 0, variant.max_mode() as i8)
            }
            _ => key.verified_descriptor(want_live),
        };
        match self.specs.get(&key) {
            Some(existing) if *existing == desc => {}
            Some(_) => {
                self.specs.insert(key, desc);
                out.hello_changed = true;
            }
            None => {
                self.specs.insert(key, desc);
                out.hello_changed = true;
                out.newly_discovered.push(key);
            }
        }
    }

    pub(super) fn remove_key(&mut self, key: VehicleSettingKey) -> bool {
        let removed = self.specs.remove(&key).is_some();
        if removed {
            self.values.remove(&key);
            self.pending_tx.remove(&key);
        }
        removed
    }

    /// Synchronize ADD HUD equipment & type (`0x0124 b7`, `0x0134 b9`, persisted `hw-prefs`).
    pub fn sync_hud_equipment(
        &mut self,
        hud_equipped: bool,
        hud_type: Option<u8>,
        hud_live_tx: bool,
        now_ms: u64,
    ) -> VehicleSettingsStep {
        let mut out = VehicleSettingsStep::default();
        self.hud_equipped = hud_equipped;
        if let Some(t) = hud_type {
            self.hud_type = Some(t);
        } else if !hud_equipped {
            self.hud_type = None;
        }
        self.hud_live_tx = hud_live_tx;

        if hud_equipped {
            for key in HUD_BASE_KEYS {
                self.promote_key(key, &mut out);
            }
            self.hydrate_cached_hud_values(now_ms, &mut out);
        } else {
            for key in HUD_ALL_KEYS {
                if self.remove_key(key) {
                    out.hello_changed = true;
                }
            }
        }
        out
    }

    fn hydrate_cached_hud_values(&mut self, now_ms: u64, out: &mut VehicleSettingsStep) {
        if let Some(active) = self.last_hud_active {
            if !self.values.contains_key(&VehicleSettingKey::HudActive) {
                self.record_rx_value(
                    VehicleSettingKey::HudActive,
                    VehicleSettingValue::Bool(active),
                    now_ms,
                    out,
                );
            }
        }
        let cached_raws: [(VehicleSettingKey, Option<u8>); 4] = [
            (VehicleSettingKey::HudHeight, self.last_hud_height_raw),
            (
                VehicleSettingKey::HudBrightness,
                self.last_hud_brightness_raw,
            ),
            (
                VehicleSettingKey::HudCalibration,
                self.last_hud_calibration_raw,
            ),
            (
                VehicleSettingKey::HudAutoBrightness,
                self.last_hud_auto_brightness_raw,
            ),
        ];
        for (key, raw_opt) in cached_raws {
            if let Some(raw) = raw_opt {
                if !self.values.contains_key(&key) {
                    if let Some(val) = decode_setting_wire(key, raw, None) {
                        self.record_rx_value(key, val, now_ms, out);
                    }
                }
            }
        }
        let allow_tilt = self.hud_type == Some(2) || self.hud_rotation_nonzero_seen;
        if allow_tilt {
            self.promote_key(VehicleSettingKey::HudTilt, out);
            if let Some(raw) = self.last_hud_rotation_raw {
                if !self.values.contains_key(&VehicleSettingKey::HudTilt) {
                    if let Some(val) = decode_setting_wire(VehicleSettingKey::HudTilt, raw, None) {
                        self.record_rx_value(VehicleSettingKey::HudTilt, val, now_ms, out);
                    }
                }
            }
        } else if self.remove_key(VehicleSettingKey::HudTilt) {
            out.hello_changed = true;
        }
    }

    /// Clear cached HUD type so simulator `--reset` drops stale J78 `HudTilt` gating cleanly.
    pub fn reset_hud_type_for_sim(&mut self) {
        self.hud_type = None;
    }

    /// Seed the realistic parked US 2016 Mazda3 Grand Touring baseline (`25` verified settings:
    /// AT6 `DoorLockMode` `0..=5`, Mono ADD HUD base 5 keys, North America units; `HudTilt` absent
    /// unless `--type j78` is injected). Used exclusively by `MzdCoreEngine::new_virtual_cmu`.
    pub fn seed_virtual_cmu_defaults(&mut self) {
        const DEFAULTS: &[(VehicleSettingKey, VehicleSettingValue)] = &[
            (
                VehicleSettingKey::WalkAwayLock,
                VehicleSettingValue::Bool(true),
            ),
            (
                VehicleSettingKey::ThreeBlinkTurnSignal,
                VehicleSettingValue::Bool(true),
            ),
            (
                VehicleSettingKey::AutoHeadlightSensitivity,
                VehicleSettingValue::Int(2),
            ),
            (VehicleSettingKey::HudHeight, VehicleSettingValue::Int(0)),
            (
                VehicleSettingKey::InteriorLightTimeoutSec,
                VehicleSettingValue::Int(15),
            ),
            (
                VehicleSettingKey::AutoRelockTimeSec,
                VehicleSettingValue::Int(60),
            ),
            (
                VehicleSettingKey::RainSensingWipers,
                VehicleSettingValue::Bool(true),
            ),
            (VehicleSettingKey::DoorLockMode, VehicleSettingValue::Int(2)),
            (
                VehicleSettingKey::HudBrightness,
                VehicleSettingValue::Int(0),
            ),
            (
                VehicleSettingKey::InteriorLightDoorOpenMin,
                VehicleSettingValue::Int(30),
            ),
            (
                VehicleSettingKey::HeadlightOffTimerSec,
                VehicleSettingValue::Int(120),
            ),
            (
                VehicleSettingKey::KeylessUnlockMode,
                VehicleSettingValue::Int(0),
            ),
            (
                VehicleSettingKey::KeylessBeepVolume,
                VehicleSettingValue::Int(2),
            ),
            (
                VehicleSettingKey::TurnSignalVolume,
                VehicleSettingValue::Int(1),
            ),
            (
                VehicleSettingKey::HeadlightOnWarningVol,
                VehicleSettingValue::Int(2),
            ),
            (VehicleSettingKey::BsmVolume, VehicleSettingValue::Int(2)),
            (
                VehicleSettingKey::FuelTripASync,
                VehicleSettingValue::Bool(false),
            ),
            (
                VehicleSettingKey::HighBeamControl,
                VehicleSettingValue::Bool(true),
            ),
            (
                VehicleSettingKey::LdwsAlertSound,
                VehicleSettingValue::Int(0),
            ),
            (VehicleSettingKey::LdwsVolume, VehicleSettingValue::Int(1)),
            (
                VehicleSettingKey::HudActive,
                VehicleSettingValue::Bool(true),
            ),
            (
                VehicleSettingKey::HudAutoBrightness,
                VehicleSettingValue::Bool(true),
            ),
            (
                VehicleSettingKey::HudCalibration,
                VehicleSettingValue::Int(0),
            ),
            (
                VehicleSettingKey::DistanceUnitMiles,
                VehicleSettingValue::Bool(true),
            ),
            (
                VehicleSettingKey::TempUnitFahrenheit,
                VehicleSettingValue::Bool(true),
            ),
        ];
        self.door_lock_variant = Some(DoorLockVariant::At6);
        self.hud_equipped = true;
        self.hud_type = Some(0);
        // Seed raw HUD caches matching neutral defaults (`active=true`, height=0 -> raw 14,
        // brightness=0 -> raw 20, calibration=0 -> raw 2, auto_brightness=true -> raw 0,
        // rotation=0 -> raw 3) so `--equipped off -> --equipped on/--reset` re-hydrates all 5
        // base `Hud*` `HalEvent::VehicleSetting` events identically to live CAN RX.
        self.last_hud_active = Some(true);
        self.last_hud_height_raw = Some(14);
        self.last_hud_brightness_raw = Some(20);
        self.last_hud_calibration_raw = Some(2);
        self.last_hud_auto_brightness_raw = Some(0);
        self.last_hud_rotation_raw = Some(3);
        let mut step = VehicleSettingsStep::default();
        for &(key, val) in DEFAULTS {
            self.promote_key(key, &mut step);
            self.values.insert(key, val);
        }
    }

    /// Synchronize one already-verified setting value in virtual CMU simulator mode (e.g.
    /// bidirectional `EnergyEconomy.dist_unit_cfg` <-> `DistanceUnitMiles` parity).
    pub fn set_sim_value(
        &mut self,
        key: VehicleSettingKey,
        value: VehicleSettingValue,
    ) -> Option<HalEvent> {
        if !self.specs.contains_key(&key) {
            return None;
        }
        self.values.insert(key, value);
        Some(HalEvent::VehicleSetting {
            key_id: key,
            key: key.as_str().to_owned(),
            value,
        })
    }

    pub(super) fn record_rx_value(
        &mut self,
        key: VehicleSettingKey,
        val: VehicleSettingValue,
        now_ms: u64,
        out: &mut VehicleSettingsStep,
    ) {
        if let Some(&(target, until_ms)) = self.pending_tx.get(&key) {
            if val == target {
                self.pending_tx.remove(&key);
            } else if now_ms < until_ms {
                return;
            } else {
                self.pending_tx.remove(&key);
            }
        }
        if self.values.get(&key) != Some(&val) {
            self.values.insert(key, val);
            out.events.push(HalEvent::VehicleSetting {
                key_id: key,
                key: key.as_str().to_owned(),
                value: val,
            });
        }
    }

    /// Validate interlocks, policy, and value bounds for a `CmdSetVehicleSetting` write,
    /// returning the canonical `(key_id, key_str, HwBusCommand)` on success or `(AckStatus, detail)`.
    pub fn try_write(
        &mut self,
        key_id: VehicleSettingKey,
        key: &str,
        value: VehicleSettingValue,
        ctx: SettingWriteContext,
    ) -> Result<(VehicleSettingKey, String, HwBusCommand), (AckStatus, &'static str)> {
        if ctx.reverse_active {
            return Err((
                AckStatus::InhibitedByReverse,
                "vehicle setting inhibited in reverse",
            ));
        }
        if key_id != VehicleSettingKey::Custom
            && !key.is_empty()
            && VehicleSettingKey::from_key_str(key) != key_id
        {
            return Err((
                AckStatus::BadRequest,
                "vehicle setting key_id and key string mismatch",
            ));
        }
        let resolved_id = if key_id != VehicleSettingKey::Custom {
            key_id
        } else {
            VehicleSettingKey::from_key_str(key)
        };
        if resolved_id == VehicleSettingKey::Custom {
            return Err((AckStatus::Unsupported, "unknown vehicle setting key"));
        }
        let Some(spec) = self.specs.get(&resolved_id) else {
            return Err((
                AckStatus::Unsupported,
                "vehicle setting unsupported on this vehicle",
            ));
        };
        if spec.support == CapabilitySupport::Unsupported {
            return Err((
                AckStatus::Unsupported,
                "vehicle setting unsupported on this vehicle",
            ));
        }
        if !spec.live_tx || !self.bcm_live_tx || (resolved_id.is_hud() && !self.hud_live_tx) {
            return Err((
                AckStatus::DisabledByPolicy,
                "vehicle setting live TX disabled by policy",
            ));
        }
        if !ctx.ignition_active {
            return Err((
                AckStatus::BlockedByInterlock,
                "vehicle setting requires ignition on",
            ));
        }
        if resolved_id.requires_parked() && !ctx.is_parked {
            return Err((
                AckStatus::BlockedByInterlock,
                "vehicle setting requires parked vehicle",
            ));
        }
        resolved_id
            .validate_value(value, self.door_lock_variant.map(DoorLockVariant::max_mode))
            .map_err(|reason| (AckStatus::InvalidValue, reason))?;
        let Some(bus_cmd) = encode_setting_tx(resolved_id, value, self.door_lock_variant) else {
            return Err((
                AckStatus::InvalidValue,
                "vehicle setting value cannot be encoded",
            ));
        };
        self.values.insert(resolved_id, value);
        self.pending_tx.insert(
            resolved_id,
            (value, ctx.now_ms.saturating_add(SETTING_TX_SETTLE_MS)),
        );
        Ok((resolved_id, resolved_id.as_str().to_owned(), bus_cmd))
    }

    /// Encode `CmdSetHudBrightness { percent }` onto `0x0133 [0xDD, 0x60, wire]` and keep
    /// [`VehicleSettingKey::HudBrightness`] + its `450 ms` echo guard synchronized.
    pub fn record_hud_brightness_pct_tx(
        &mut self,
        percent: u8,
        now_ms: u64,
    ) -> Option<(HwBusCommand, Option<HalEvent>)> {
        let (step, wire) = hud_brightness_pct_to_step(percent)?;
        let cmd = make_ctrl3_cmd(MSG_HUD_SETTINGS_TX, [0xdd, 0x60], wire);
        let ev = if self.specs.contains_key(&VehicleSettingKey::HudBrightness) {
            let val = VehicleSettingValue::Int(step);
            self.values.insert(VehicleSettingKey::HudBrightness, val);
            self.pending_tx.insert(
                VehicleSettingKey::HudBrightness,
                (val, now_ms.saturating_add(SETTING_TX_SETTLE_MS)),
            );
            Some(HalEvent::VehicleSetting {
                key_id: VehicleSettingKey::HudBrightness,
                key: VehicleSettingKey::HudBrightness.as_str().to_owned(),
                value: val,
            })
        } else {
            None
        };
        Some((cmd, ev))
    }

    pub fn descriptors(&self) -> Vec<VehicleSettingDescriptor> {
        self.specs.values().cloned().collect()
    }

    pub fn verified_bcm_mask(&self) -> u32 {
        let mut mask = 0u32;
        for spec in self.specs.values() {
            if spec.support == CapabilitySupport::Verified {
                mask |= spec.key_id.mask_bit();
            }
        }
        mask
    }

    pub fn initial_events(&self) -> Vec<HalEvent> {
        self.values
            .iter()
            .filter(|(k, _)| self.specs.contains_key(k))
            .map(|(&key_id, &value)| HalEvent::VehicleSetting {
                key_id,
                key: key_id.as_str().to_owned(),
                value,
            })
            .collect()
    }

    pub fn cached_value(&self, key: VehicleSettingKey) -> Option<VehicleSettingValue> {
        self.values.get(&key).copied()
    }
}
