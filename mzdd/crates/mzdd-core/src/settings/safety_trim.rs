// SPDX-License-Identifier: GPL-3.0-or-later
//! Multi-year, multi-trim, and multi-region safety settings gating (`SBS`, `SCBS`, `DRSS`, `LDWS`)
//! driven strictly by as-built `0x0123` GCC blocks (`BF01`, `BF05`, `BF06`, `BF09`) plus live ECU
//! status bytes (`0x0142`, `0x013E`, `0x0139`, `0x0118`).
//!
//! Fails closed whenever required as-built configuration blocks have not yet arrived or report
//! unseen/unsupported values, and reconciles cleanly regardless of arrival order between `0x0123`
//! and ECU status frames.

use super::codec::{decode_bool_1_2, decode_setting_wire, is_status_supported};
use super::controller::VehicleSettingsController;
use super::VehicleSettingsStep;
use crate::bus::{SafetyTrimBusDelta, VehicleSettingsBusDelta};
use mzd_protocol::{
    VehicleCapabilitiesEvent, VehicleSettingKey, VehicleSettingValue, VEH_CAP_BLK_BF01,
    VEH_CAP_BLK_BF05,
};

/// Vehicle market destination class derived from `0x0123 BF01 payload[2]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MarketRegion {
    /// North America (`2` = US, `10` = MX, `12` = CA).
    NorthAmerica,
    /// Europe & UK (`3` = EU, `4` = UK).
    Europe,
    /// Other valid factory destination codes (`1` = JP, `5..=9`, `11`).
    Other,
}

/// Active SCBS hardware architecture derived strictly from `0x0123 BF09 payload[7]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScbsArchitecture {
    /// Confirmed no SCBS (`0` or `1`) or unsupported unknown code (`>= 6`).
    Absent,
    /// Legacy IR-laser SCBS (`2` or `3`): RX `0x0118 p[6]` (`0|1`), TX `0x0131 [DD 51 0|1]`.
    LegacyLaser,
    /// Facelift camera SCBS (`4` or `5`): RX `0x013E p[7]` (`1|2`), TX `0x0125 [DD 01 01 DA 26 1|2]`.
    CameraFsc,
}

/// Active SBS alert-distance transport derived from `BF05`, `BF09`, and `BF01`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SbsDistanceTransport {
    /// Radar/CCM 2-step (`0=Far, 1=Near`): RX `0x0142 p[2]` (`1|2`), TX `0x012D [DD 30 01 DD 32 1|2]`.
    RadarCcm,
    /// Facelift camera FSC 3-step (`0=Far, 1=Medium, 2=Near`): RX `0x013E p[8]` (`1..=3`),
    /// TX `0x0125 [DD 01 01 DA 27 1|2|3]`.
    CameraFsc,
}

/// Owning multi-trim / multi-region safety configuration & cached status-byte state.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct SafetyTrimState {
    destination_region: Option<u8>,
    pcs_mrcc_type: Option<u8>,
    fsc_type: Option<u8>,
    ica_type: Option<u8>,
    ccm_sbs_enabled: Option<u8>,
    ccm_sbs_distance: Option<u8>,
    ccm_drss_enabled: Option<u8>,
    ccm_drss_distance: Option<u8>,
    hec_sbs_vol: Option<u8>,
    hec_scbs_legacy: Option<u8>,
    fsc_ldws_timing: Option<u8>,
    fsc_ldws_sens: Option<u8>,
    fsc_scbs_camera_mode: Option<u8>,
    fsc_scbs_camera_distance: Option<u8>,
}

impl SafetyTrimState {
    #[cfg(feature = "sim")]
    pub(super) fn seed_virtual_cmu_na_gt(&mut self) {
        self.destination_region = Some(2); // North America (US)
        self.pcs_mrcc_type = Some(7); // DRSS + SBS + MRCC
        self.fsc_type = Some(2); // LDW + HBC
        self.ica_type = Some(2); // Legacy IR-laser SCBS
    }

    pub(super) const fn market_region(&self) -> Option<MarketRegion> {
        match self.destination_region {
            Some(2 | 10 | 12) => Some(MarketRegion::NorthAmerica),
            Some(3 | 4) => Some(MarketRegion::Europe),
            Some(1 | 5..=9 | 11) => Some(MarketRegion::Other),
            None | Some(0 | 13..=255) => None,
        }
    }

    /// True strictly for SBS-equipped `PCS_MRCC_Types` (`2 | 4 | 7 | 11`); fails closed on
    /// FOW-only trims (`5 | 8 | 9 | 12`), MRCC/DRSS-only trims (`3 | 6 | 10`), and unseen codes.
    pub(super) const fn sbs_installed(&self) -> bool {
        matches!(self.pcs_mrcc_type, Some(2 | 4 | 7 | 11))
    }

    /// True strictly for DRSS-equipped `PCS_MRCC_Types` (`6 | 7 | 8 | 10 | 11 | 12`).
    pub(super) const fn drss_installed(&self) -> bool {
        matches!(self.pcs_mrcc_type, Some(6 | 7 | 8 | 10 | 11 | 12))
    }

    /// True strictly for LDW-equipped `FSC_Types` (`2 | 4 | 5 | 7 | 9 | 10`); fails closed on
    /// LAS-equipped facelift trims (`11 | 12 | 13`), HBC-only trims (`3 | 8`), and unseen codes.
    pub(super) const fn ldw_installed(&self) -> bool {
        matches!(self.fsc_type, Some(2 | 4 | 5 | 7 | 9 | 10))
    }

    /// Confirmed SCBS hardware architecture from `0x0123 BF09 p[7]`, or `None` while unobserved.
    pub(super) const fn scbs_arch(&self) -> Option<ScbsArchitecture> {
        match self.ica_type {
            None => None,
            Some(2 | 3) => Some(ScbsArchitecture::LegacyLaser),
            Some(4 | 5) => Some(ScbsArchitecture::CameraFsc),
            Some(_) => Some(ScbsArchitecture::Absent),
        }
    }

    /// Active SBS/SCBS warning-distance transport (`RadarCcm` 2-step vs `CameraFsc` 3-step), or
    /// `None` when unequipped, unobserved, or suppressed (EU/UK radar SBS hides alert distance).
    pub(super) const fn sbs_distance_transport(&self) -> Option<SbsDistanceTransport> {
        match self.scbs_arch() {
            Some(ScbsArchitecture::CameraFsc) => Some(SbsDistanceTransport::CameraFsc),
            Some(ScbsArchitecture::LegacyLaser | ScbsArchitecture::Absent) => {
                if !self.sbs_installed() {
                    return None;
                }
                match self.market_region() {
                    Some(MarketRegion::NorthAmerica | MarketRegion::Other) => {
                        Some(SbsDistanceTransport::RadarCcm)
                    }
                    Some(MarketRegion::Europe) | None => None,
                }
            }
            None => None,
        }
    }

    /// True when SBS/SCBS buzzer volume (`0x0139 p[6]` / `0x012F DD 7B`) is equipped:
    /// either radar SBS (`BF05`) or facelift camera SCBS (`BF09 4|5`).
    pub(super) const fn sbs_volume_installed(&self) -> bool {
        self.sbs_installed() || matches!(self.scbs_arch(), Some(ScbsArchitecture::CameraFsc))
    }

    /// Trim-specific inclusive bounds for `SbsWarningDistance` (`0..=1` radar, `0..=2` camera).
    pub(super) const fn sbs_distance_bounds(&self) -> Option<(i8, i8)> {
        match self.sbs_distance_transport() {
            Some(SbsDistanceTransport::RadarCcm) => Some((0, 1)),
            Some(SbsDistanceTransport::CameraFsc) => Some((0, 2)),
            None => None,
        }
    }

    /// Region-specific inclusive bounds for `LdwsTiming` (`1..=2` in NA, `0..=3` elsewhere).
    pub(super) const fn ldws_timing_bounds(&self) -> Option<(i8, i8)> {
        match self.market_region() {
            Some(MarketRegion::NorthAmerica) => Some((1, 2)),
            Some(MarketRegion::Europe | MarketRegion::Other) => Some((0, 3)),
            None => None,
        }
    }

    /// True in North America where `LdwsWarningSensitivity` supports only `0` (Often) and `2`
    /// (Rare) and rejects `1` (Medium).
    pub(super) const fn rejects_ldws_medium_sensitivity(&self) -> bool {
        matches!(self.market_region(), Some(MarketRegion::NorthAmerica))
    }

    fn apply_trim_delta(&mut self, trim: &SafetyTrimBusDelta) -> bool {
        let mut touched = false;
        if let Some(d) = trim.destination_region.filter(|&v| v != 0xff) {
            self.destination_region = Some(d);
            touched = true;
        }
        if let Some(p) = trim.pcs_mrcc_type.filter(|&v| v != 0xff) {
            self.pcs_mrcc_type = Some(p);
            touched = true;
        }
        if let Some(f) = trim.fsc_type.filter(|&v| v != 0xff) {
            self.fsc_type = Some(f);
            touched = true;
        }
        if let Some(i) = trim.ica_type.filter(|&v| v != 0xff) {
            self.ica_type = Some(i);
            touched = true;
        }
        touched
    }

    fn apply_status_delta(&mut self, delta: &VehicleSettingsBusDelta) -> bool {
        let mut touched = self.apply_trim_delta(&delta.safety_trim);
        let one_based_fields: [(&mut Option<u8>, Option<u8>); 9] = [
            (&mut self.ccm_sbs_enabled, delta.ccm_sbs_enabled),
            (&mut self.ccm_sbs_distance, delta.ccm_sbs_warning_distance),
            (&mut self.ccm_drss_enabled, delta.ccm_drss_enabled),
            (&mut self.ccm_drss_distance, delta.ccm_drss_warning_distance),
            (&mut self.hec_sbs_vol, delta.hec_sbs_vol),
            (&mut self.fsc_ldws_timing, delta.fsc_ldws_timing),
            (&mut self.fsc_ldws_sens, delta.fsc_ldws_warning_sensitivity),
            (&mut self.fsc_scbs_camera_mode, delta.fsc_scbs_camera_mode),
            (
                &mut self.fsc_scbs_camera_distance,
                delta.fsc_scbs_camera_distance,
            ),
        ];
        for (slot, incoming) in one_based_fields {
            if let Some(raw) = incoming {
                if raw != 0xff || slot.is_none() {
                    *slot = Some(raw);
                    touched = true;
                }
            }
        }
        if let Some(raw) = delta.hec_scbs_enabled_raw.filter(|&r| r <= 1) {
            self.hec_scbs_legacy = Some(raw);
            touched = true;
        }
        touched
    }
}

impl VehicleSettingsController {
    /// Update safety-trim gating from `EvtVehicleCapabilities` (`BF01` destination region and
    /// `BF05` `PCS_MRCC_Types`) and reconcile affected safety descriptors immediately.
    pub fn on_capabilities(
        &mut self,
        caps: &VehicleCapabilitiesEvent,
        now_ms: u64,
    ) -> VehicleSettingsStep {
        let mut out = VehicleSettingsStep::default();
        let trim = SafetyTrimBusDelta {
            destination_region: caps
                .has_block(VEH_CAP_BLK_BF01)
                .then_some(caps.destination_region),
            pcs_mrcc_type: caps
                .has_block(VEH_CAP_BLK_BF05)
                .then_some(caps.pcs_mrcc_type),
            ..SafetyTrimBusDelta::default()
        };
        if self.safety_trim.apply_trim_delta(&trim) {
            self.reconcile_safety_settings(now_ms, &mut out);
        }
        out
    }

    /// Update SCBS hardware architecture from `0x0123 BF09 p[7]` (`ICA_Types`) and reconcile
    /// `SbsEnabled`, `SbsWarningDistance`, `SbsVolume`, and `ScbsEnabled` descriptors immediately.
    pub fn on_ica_type(&mut self, ica_type: u8, now_ms: u64) -> VehicleSettingsStep {
        let mut out = VehicleSettingsStep::default();
        if ica_type == 0xff {
            return out;
        }
        self.safety_trim.ica_type = Some(ica_type);
        self.reconcile_safety_settings(now_ms, &mut out);
        out
    }

    pub(super) fn apply_safety_rx(
        &mut self,
        delta: &VehicleSettingsBusDelta,
        now_ms: u64,
        out: &mut VehicleSettingsStep,
    ) {
        if self.safety_trim.apply_status_delta(delta) {
            self.reconcile_safety_settings(now_ms, out);
        }
    }

    fn sync_safety_key(
        &mut self,
        key: VehicleSettingKey,
        resolved: Option<(VehicleSettingValue, Option<(i8, i8)>)>,
        now_ms: u64,
        out: &mut VehicleSettingsStep,
    ) {
        if let Some((val, bounds)) = resolved {
            match bounds {
                Some((min_v, max_v)) => self.promote_key_with_bounds(key, min_v, max_v, out),
                None => self.promote_key(key, out),
            }
            self.record_rx_value(key, val, now_ms, out);
        } else if self.remove_key(key) {
            out.hello_changed = true;
        }
    }

    fn resolve_sbs_enabled(&self) -> Option<(VehicleSettingValue, Option<(i8, i8)>)> {
        // On facelift camera SCBS trims (`ICA_Types 4|5`), `ScbsEnabled` (`0x013E p[7]` /
        // `0x0125 DA 26`) is the unified SBS/SCBS toggle and legacy `0x0142 p[1]` is hidden.
        let allow_legacy_sbs = self.safety_trim.sbs_installed()
            && matches!(
                self.safety_trim.scbs_arch(),
                Some(ScbsArchitecture::LegacyLaser | ScbsArchitecture::Absent)
            );
        let raw = self
            .safety_trim
            .ccm_sbs_enabled
            .filter(|&r| allow_legacy_sbs && is_status_supported(r))?;
        decode_bool_1_2(raw).map(|v| (v, None))
    }

    fn resolve_sbs_distance(&self) -> Option<(VehicleSettingValue, Option<(i8, i8)>)> {
        match self.safety_trim.sbs_distance_transport()? {
            SbsDistanceTransport::RadarCcm => {
                let raw = self
                    .safety_trim
                    .ccm_sbs_distance
                    .filter(|&r| matches!(r, 1 | 2))?;
                Some((VehicleSettingValue::Int(i32::from(raw - 1)), Some((0, 1))))
            }
            SbsDistanceTransport::CameraFsc => {
                let raw = self
                    .safety_trim
                    .fsc_scbs_camera_distance
                    .filter(|&r| matches!(r, 1..=3))?;
                Some((VehicleSettingValue::Int(i32::from(raw - 1)), Some((0, 2))))
            }
        }
    }

    fn resolve_scbs_enabled(&self) -> Option<(VehicleSettingValue, Option<(i8, i8)>)> {
        match self.safety_trim.scbs_arch()? {
            ScbsArchitecture::LegacyLaser => {
                let raw = self.safety_trim.hec_scbs_legacy.filter(|&r| r <= 1)?;
                Some((VehicleSettingValue::Bool(raw == 1), None))
            }
            ScbsArchitecture::CameraFsc => {
                let raw = self
                    .safety_trim
                    .fsc_scbs_camera_mode
                    .filter(|&r| is_status_supported(r))?;
                decode_bool_1_2(raw).map(|v| (v, None))
            }
            ScbsArchitecture::Absent => None,
        }
    }

    fn reconcile_safety_settings(&mut self, now_ms: u64, out: &mut VehicleSettingsStep) {
        self.sync_safety_key(
            VehicleSettingKey::SbsEnabled,
            self.resolve_sbs_enabled(),
            now_ms,
            out,
        );
        self.sync_safety_key(
            VehicleSettingKey::SbsWarningDistance,
            self.resolve_sbs_distance(),
            now_ms,
            out,
        );
        let drss_en = self
            .safety_trim
            .ccm_drss_enabled
            .filter(|&r| self.safety_trim.drss_installed() && is_status_supported(r))
            .and_then(decode_bool_1_2)
            .map(|v| (v, None));
        self.sync_safety_key(VehicleSettingKey::DrssEnabled, drss_en, now_ms, out);

        let drss_dist = self
            .safety_trim
            .ccm_drss_distance
            .filter(|&r| self.safety_trim.drss_installed() && is_status_supported(r))
            .and_then(|r| decode_setting_wire(VehicleSettingKey::DrssWarningDistance, r, None))
            .map(|v| (v, Some((0, 2))));
        self.sync_safety_key(
            VehicleSettingKey::DrssWarningDistance,
            drss_dist,
            now_ms,
            out,
        );

        let sbs_vol = self
            .safety_trim
            .hec_sbs_vol
            .filter(|&r| self.safety_trim.sbs_volume_installed() && is_status_supported(r))
            .and_then(|r| decode_setting_wire(VehicleSettingKey::SbsVolume, r, None))
            .map(|v| (v, Some((0, 2))));
        self.sync_safety_key(VehicleSettingKey::SbsVolume, sbs_vol, now_ms, out);

        self.sync_safety_key(
            VehicleSettingKey::ScbsEnabled,
            self.resolve_scbs_enabled(),
            now_ms,
            out,
        );

        let ldws_bounds = self.safety_trim.ldws_timing_bounds();
        let ldws_timing = ldws_bounds.and_then(|bounds| {
            self.safety_trim
                .fsc_ldws_timing
                .filter(|&r| self.safety_trim.ldw_installed() && is_status_supported(r))
                .and_then(|r| decode_setting_wire(VehicleSettingKey::LdwsTiming, r, None))
                .filter(|v| {
                    matches!(
                        *v,
                        VehicleSettingValue::Int(i)
                            if (i32::from(bounds.0)..=i32::from(bounds.1)).contains(&i)
                    )
                })
                .map(|v| (v, Some(bounds)))
        });
        self.sync_safety_key(VehicleSettingKey::LdwsTiming, ldws_timing, now_ms, out);

        let reject_medium = self.safety_trim.rejects_ldws_medium_sensitivity();
        let ldws_sens = self
            .safety_trim
            .market_region()
            .and_then(|_| {
                self.safety_trim
                    .fsc_ldws_sens
                    .filter(|&r| self.safety_trim.ldw_installed() && is_status_supported(r))
            })
            .and_then(|r| decode_setting_wire(VehicleSettingKey::LdwsWarningSensitivity, r, None))
            .filter(|v| !(reject_medium && *v == VehicleSettingValue::Int(1)))
            .map(|v| (v, Some((0, 2))));
        self.sync_safety_key(
            VehicleSettingKey::LdwsWarningSensitivity,
            ldws_sens,
            now_ms,
            out,
        );
    }
}
