// SPDX-License-Identifier: GPL-3.0-or-later
//! Board-agnostic FM/AM Tuner State, RDS Metadata Application, and Fail-Closed OEM HUD/BCM Policy.

use crate::bus::HwBusCommand;
use crate::radio_search::channel_freq_khz;
use crate::rds::{RdsGroupDecoder, RdsMetadataUpdate, RdsRawGroup};
use crate::settings::{SettingWriteContext, VehicleSettingsController, VehicleSettingsStep};
use mzd_protocol::{
    AckStatus, CapabilitySupport, HalEvent, HudGuidanceSource, RadioBand, VehicleRegion,
    VehicleSettingDescriptor, VehicleSettingKey, VehicleSettingValue, AM_NA_MAX_KHZ, AM_NA_MIN_KHZ,
    AM_NA_STEP_KHZ, FM_NA_MAX_KHZ, FM_NA_MIN_KHZ, FM_NA_STEP_KHZ,
};

pub const FM_MIN_KHZ: u32 = FM_NA_MIN_KHZ;
pub const FM_MAX_KHZ: u32 = FM_NA_MAX_KHZ;
pub const FM_STEP_KHZ: u32 = FM_NA_STEP_KHZ;
pub const AM_MIN_KHZ: u32 = AM_NA_MIN_KHZ;
pub const AM_MAX_KHZ: u32 = AM_NA_MAX_KHZ;
pub const AM_STEP_KHZ: u32 = AM_NA_STEP_KHZ;

pub const fn is_valid_frequency(band: RadioBand, freq_khz: u32) -> bool {
    band.is_valid_frequency(VehicleRegion::NorthAmerica, freq_khz)
}

#[derive(Debug, Clone)]
pub struct TunerController {
    pub bus_tx_enabled: bool,
    pub region: VehicleRegion,
    pub band: RadioBand,
    pub freq_khz: u32,
    pub station: Option<String>,
    pub radio_text: Option<String>,
    pub pty: Option<String>,
    pub stereo: bool,
    pub signal: u8,
    /// Channel whose digital sound is playing, `1` = HD1.
    pub hd_subchannel: Option<u8>,
    /// HD Radio channel that was chosen with the station, `1` = HD1.
    pub hd_channel: u8,
    /// `false` after a hardware seek until the tuner says where it stopped (`0x0198`).
    pub freq_known: bool,
    /// Where the last seek began.
    seek_from_khz: u32,
    /// Frequency and HD Radio channel of the station that played before the last seek.
    left_station: (u32, u8),
    /// The tuner decides on the station, from a hardware seek to the next [`tune`](Self::tune).
    follows_tuner: bool,
    /// The name that the tuner reported last, for this station.
    reported_name: Option<String>,
    rds_decoder: RdsGroupDecoder,
}

impl Default for TunerController {
    fn default() -> Self {
        Self::with_region(VehicleRegion::NorthAmerica)
    }
}

impl TunerController {
    pub fn with_region(region: VehicleRegion) -> Self {
        let freq_khz = match region {
            VehicleRegion::Japan => 80_000,
            _ => 89_900,
        };
        Self {
            bus_tx_enabled: false,
            region,
            band: RadioBand::Fm,
            freq_khz,
            station: None,
            radio_text: None,
            pty: None,
            stereo: true,
            signal: 75,
            hd_subchannel: None,
            hd_channel: 1,
            freq_known: true,
            seek_from_khz: freq_khz,
            left_station: (freq_khz, 1),
            follows_tuner: false,
            reported_name: None,
            rds_decoder: RdsGroupDecoder::new(region),
        }
    }

    /// Store the station. [`TauRouteGate::tune`](crate::audio::TauRouteGate::tune) sends it.
    pub fn tune(
        &mut self,
        band: RadioBand,
        freq_khz: u32,
        hd_channel: u8,
    ) -> Result<(), AckStatus> {
        if !band.is_valid_frequency(self.region, freq_khz) {
            return Err(AckStatus::InvalidValue);
        }
        // The analog texts go on if only the channel changes.
        let is_same = (self.freq_known, self.band, self.freq_khz) == (true, band, freq_khz);
        if !(is_same && hd_channel != self.hd_channel) {
            self.forget_texts();
        }
        self.band = band;
        self.freq_khz = freq_khz;
        self.hd_channel = hd_channel;
        self.freq_known = true;
        self.follows_tuner = false;
        Ok(())
    }

    /// Step one channel. [`TauRouteGate::seek`](crate::audio::TauRouteGate::seek) sends the seek.
    pub fn seek(&mut self, up: bool) {
        self.left_station = self.last_station();
        self.seek_from_khz = self.freq_khz;
        self.freq_khz = self.band.step_frequency(self.region, self.freq_khz, up);
        self.hd_channel = 1;
        self.forget_texts();
    }

    /// Frequency and HD Radio channel of the station that is playing, or that was before the tuner set
    /// off for another one.
    pub fn last_station(&self) -> (u32, u8) {
        if self.freq_known {
            (self.freq_khz, self.hd_channel)
        } else {
            self.left_station
        }
    }

    /// Whether the last [`seek`](Self::seek) went to the tuner, which stops by itself.
    pub fn set_hardware_seek(&mut self, by_tuner: bool) {
        self.freq_known = !by_tuner;
        self.follows_tuner = by_tuner;
    }

    /// The tuner says where it is. This counts after a hardware seek only: following a direct tune, a
    /// late report could bring back the station before. Returns `true` if the frequency changed.
    pub fn on_channel(&mut self, band: RadioBand, channel: u16, settled: bool) -> bool {
        let Some(freq_khz) = channel_freq_khz(band, self.region, channel) else {
            return false;
        };
        if !self.follows_tuner || band != self.band {
            return false;
        }
        self.freq_known = settled;
        // A seek begins where it was: going back there for a moment would only look like an error.
        if freq_khz == self.freq_khz || (!settled && freq_khz == self.seek_from_khz) {
            return false;
        }
        self.freq_khz = freq_khz;
        self.hd_channel = 1;
        self.forget_texts();
        true
    }

    /// What the station on this channel calls itself, or that it says nothing. Returns `true` if that
    /// is new. The tuner repeats it often; a name from [`push_rds_group`](Self::push_rds_group) stays.
    pub fn on_name(&mut self, band: RadioBand, channel: u16, name: &Option<String>) -> bool {
        let here = band == self.band
            && channel_freq_khz(band, self.region, channel) == Some(self.freq_khz);
        if !here || *name == self.reported_name {
            return false;
        }
        self.reported_name.clone_from(name);
        let is_new = self.station != *name;
        self.station.clone_from(name);
        is_new
    }

    pub(crate) fn clear_hardware_station(&mut self) {
        self.freq_khz = 0;
        self.signal = 0;
        self.stereo = false;
        self.freq_known = false;
        self.forget_texts();
    }

    fn forget_texts(&mut self) {
        self.station = None;
        self.reported_name = None;
        self.radio_text = None;
        self.pty = None;
        self.hd_subchannel = None;
        self.rds_decoder.reset();
    }

    /// Feed a raw IEC 62106 / NRSC-4-B 4-block RDS/RBDS group (e.g. from UART5 SDLP `0x01`)
    /// through the stateful region-aware group accumulator and apply any resulting delta.
    pub fn push_rds_group(&mut self, group: RdsRawGroup) -> bool {
        let Some(update) = self.rds_decoder.push_group(group) else {
            return false;
        };
        self.apply_rds_update(&update)
    }

    /// Apply a normalized RDS/HD station metadata delta (from UART5 SDLP or VIP `VBS_RADIO`),
    /// returning `true` only when at least one published `EvtTuner` field actually changed.
    pub fn apply_rds_update(&mut self, update: &RdsMetadataUpdate) -> bool {
        let mut changed = false;
        if update.pi_changed {
            let cleared_any = self.station.take().is_some()
                | self.radio_text.take().is_some()
                | self.pty.take().is_some()
                | self.hd_subchannel.take().is_some();
            if cleared_any {
                changed = true;
            }
        }
        if let Some(ref ps) = update.station {
            let trimmed = ps.trim();
            if !trimmed.is_empty()
                && trimmed.len() <= 128
                && self.station.as_deref() != Some(trimmed)
            {
                self.station = Some(trimmed.to_string());
                changed = true;
            }
        }
        if let Some(ref rt) = update.radio_text {
            let trimmed = rt.trim();
            if !trimmed.is_empty()
                && trimmed.len() <= 128
                && self.radio_text.as_deref() != Some(trimmed)
            {
                self.radio_text = Some(trimmed.to_string());
                changed = true;
            }
        }
        if let Some(ref pty) = update.pty {
            let trimmed = pty.trim();
            if !trimmed.is_empty() && trimmed.len() <= 128 && self.pty.as_deref() != Some(trimmed) {
                self.pty = Some(trimmed.to_string());
                changed = true;
            }
        }
        if let Some(hd) = update.hd_subchannel {
            if self.hd_subchannel != Some(hd) {
                self.hd_subchannel = Some(hd);
                changed = true;
            }
        }
        changed
    }

    pub fn to_hal_event(&self) -> HalEvent {
        HalEvent::Tuner {
            band: self.band,
            freq_khz: self.freq_khz,
            station: self.station.clone(),
            radio_text: self.radio_text.clone(),
            pty: self.pty.clone(),
            stereo: self.stereo,
            signal: self.signal,
            hd_subchannel: self.hd_subchannel,
        }
    }
}

/// Fail-closed OEM Bus TX policy.
///
/// - `hud_support` / `hud_live_tx` start strictly OFF (`Unsupported` / `false`) until live
///   `0x0124`/`0x0134` or persisted `hw-prefs` confirms ADD HUD equipment.
/// - `bcm_live_tx` defaults `true` (override with `MZD_BCM_LIVE_TX=0`), while
///   [`VehicleSettingsController`] starts strictly empty (`verified_bcm_mask == 0` -> `Unsupported`
///   on bench CMUs and unequipped trims until real ECU status bytes `1..=254` are observed!).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OemBusTxPolicy {
    pub hud_support: CapabilitySupport,
    pub hud_live_tx: bool,
    pub bcm_live_tx: bool,
}

impl Default for OemBusTxPolicy {
    fn default() -> Self {
        Self {
            hud_support: CapabilitySupport::Unsupported,
            hud_live_tx: false,
            bcm_live_tx: true,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct OemControls {
    pub policy: OemBusTxPolicy,
    hud_owner: Option<HudGuidanceSource>,
    pub settings: VehicleSettingsController,
}

impl OemControls {
    pub fn new(policy: OemBusTxPolicy) -> Self {
        Self {
            policy,
            hud_owner: None,
            settings: VehicleSettingsController::new(policy.bcm_live_tx, policy.hud_live_tx),
        }
    }

    pub fn set_hud_nav(
        &mut self,
        source: HudGuidanceSource,
        reverse_active: bool,
    ) -> Result<(), AckStatus> {
        if reverse_active {
            return Err(AckStatus::InhibitedByReverse);
        }
        if self.policy.hud_support == CapabilitySupport::Unsupported {
            return Err(AckStatus::Unsupported);
        }
        if !self.policy.hud_live_tx {
            return Err(AckStatus::DisabledByPolicy);
        }
        if let Some(owner) = self.hud_owner {
            if owner != source {
                return Err(AckStatus::InhibitedByTbtOwner);
            }
        }
        self.hud_owner = Some(source);
        Ok(())
    }

    pub fn clear_hud(&mut self, source: HudGuidanceSource) -> Result<(), AckStatus> {
        if self.policy.hud_support == CapabilitySupport::Unsupported {
            return Err(AckStatus::Unsupported);
        }
        if self.hud_owner == Some(source) {
            self.hud_owner = None;
        }
        Ok(())
    }

    pub const fn hud_owner(&self) -> Option<HudGuidanceSource> {
        self.hud_owner
    }

    /// Unconditionally release the active HUD guidance owner (used on safety auto-clears:
    /// Reverse engaged, ACC-OFF / Stealth-Dark / shutdown quiesce, Guest disconnect, or
    /// non-HUD equipment demotion).
    pub fn release_hud_owner(&mut self) {
        self.hud_owner = None;
    }

    /// Synchronize the arbitrated HUD guidance owner from simulator injection
    /// (`SimInject::HudStatus`) so `CmdSetHudNav` enforces `InhibitedByTbtOwner` consistently.
    pub fn set_hud_owner_for_sim(&mut self, owner: Option<HudGuidanceSource>) {
        self.hud_owner = owner;
    }

    pub fn set_hud_brightness(
        &mut self,
        percent: u8,
        reverse_active: bool,
    ) -> Result<(), AckStatus> {
        if reverse_active {
            return Err(AckStatus::InhibitedByReverse);
        }
        if self.policy.hud_support == CapabilitySupport::Unsupported {
            return Err(AckStatus::Unsupported);
        }
        if !self.policy.hud_live_tx {
            return Err(AckStatus::DisabledByPolicy);
        }
        if percent > 100 {
            return Err(AckStatus::InvalidValue);
        }
        Ok(())
    }

    pub fn set_vehicle_setting(
        &mut self,
        key_id: VehicleSettingKey,
        key: &str,
        value: VehicleSettingValue,
        ctx: SettingWriteContext,
    ) -> Result<(VehicleSettingKey, String, HwBusCommand), (AckStatus, &'static str)> {
        self.settings
            .sync_policy(self.policy.bcm_live_tx, self.policy.hud_live_tx);
        self.settings.try_write(key_id, key, value, ctx)
    }

    pub fn sync_hud_settings(
        &mut self,
        hud_equipped: bool,
        hud_type: Option<u8>,
        now_ms: u64,
    ) -> VehicleSettingsStep {
        self.settings
            .sync_policy(self.policy.bcm_live_tx, self.policy.hud_live_tx);
        self.settings
            .sync_hud_equipment(hud_equipped, hud_type, self.policy.hud_live_tx, now_ms)
    }

    pub fn setting_descriptors(&self) -> Vec<VehicleSettingDescriptor> {
        self.settings.descriptors()
    }

    pub fn verified_bcm_mask(&self) -> u32 {
        self.settings.verified_bcm_mask()
    }

    pub fn initial_setting_events(&self) -> Vec<HalEvent> {
        self.settings.initial_events()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tuner_frequency_bounds_and_fail_closed_oem_controls() {
        let mut t = TunerController::default();
        let invalid = Err(AckStatus::InvalidValue);
        assert!(t.tune(RadioBand::Fm, 89_900, 1).is_ok());
        assert_eq!(t.tune(RadioBand::Fm, 89_800, 1), invalid);
        assert!(t.tune(RadioBand::Am, 1_000, 1).is_ok());
        assert_eq!(t.tune(RadioBand::Am, 1_005, 1), invalid);

        let mut oem = OemControls::default();
        assert_eq!(
            oem.set_hud_nav(HudGuidanceSource::Guest, false),
            Err(AckStatus::Unsupported)
        );
        oem.policy = OemBusTxPolicy {
            hud_support: CapabilitySupport::Verified,
            hud_live_tx: true,
            bcm_live_tx: false,
        };
        assert_eq!(oem.set_hud_nav(HudGuidanceSource::Carplay, false), Ok(()));
        assert_eq!(
            oem.set_hud_nav(HudGuidanceSource::Guest, false),
            Err(AckStatus::InhibitedByTbtOwner)
        );
        assert_eq!(
            oem.set_hud_brightness(80, true),
            Err(AckStatus::InhibitedByReverse)
        );
    }

    #[test]
    fn tuner_rds_groups_update_state_and_reset_on_tune_seek_or_pi_change() {
        let mut t = TunerController::with_region(VehicleRegion::NorthAmerica);
        let mk_ps = |pi: u16, pty: u8, seg: u8, c0: u8, c1: u8| RdsRawGroup {
            block_a: pi,
            block_b: ((pty as u16 & 0x1F) << 5) | (seg as u16 & 0x03),
            block_c: 0,
            block_d: u16::from_be_bytes([c0, c1]),
        };

        // First segment emits PTY ("Rock"); 4th segment completes PS ("KEXP FM").
        assert!(t.push_rds_group(mk_ps(0x54A1, 5, 0, b'K', b'E')));
        assert_eq!(t.pty.as_deref(), Some("Rock"));
        assert_eq!(t.station, None);
        assert!(!t.push_rds_group(mk_ps(0x54A1, 5, 1, b'X', b'P')));
        assert!(!t.push_rds_group(mk_ps(0x54A1, 5, 2, b' ', b'F')));
        assert!(t.push_rds_group(mk_ps(0x54A1, 5, 3, b'M', b' ')));
        assert_eq!(t.station.as_deref(), Some("KEXP FM"));

        // The texts of the analog sound stay when only the HD channel of the station changes.
        let freq_khz = t.freq_khz;
        t.tune(RadioBand::Fm, freq_khz, 2).unwrap();
        assert_eq!(t.station.as_deref(), Some("KEXP FM"));
        t.tune(RadioBand::Fm, freq_khz, 1).unwrap();
        assert_eq!(t.station.as_deref(), Some("KEXP FM"));

        // PI change without explicit tune/seek clears stale station name immediately.
        assert!(t.push_rds_group(mk_ps(0x6100, 14, 0, b'K', b'N')));
        assert_eq!(t.station, None);
        assert_eq!(t.pty.as_deref(), Some("Jazz"));

        // Direct tune resets in-flight PS segments so subsequent segments cannot splice old data.
        t.tune(RadioBand::Fm, 90_300, 1).unwrap();
        assert_eq!(t.station, None);
        assert_eq!(t.pty, None);
        assert!(t.push_rds_group(mk_ps(0x6100, 14, 1, b'K', b'X')));
        assert!(!t.push_rds_group(mk_ps(0x6100, 14, 2, b' ', b'F')));
        assert!(!t.push_rds_group(mk_ps(0x6100, 14, 3, b'M', b' ')));
        assert_eq!(
            t.station, None,
            "segment 0 was cleared by tune() so PS must wait for fresh segment 0"
        );
    }
}
