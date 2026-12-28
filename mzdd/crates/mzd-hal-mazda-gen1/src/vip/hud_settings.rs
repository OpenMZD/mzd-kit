// SPDX-License-Identifier: GPL-3.0-or-later
//! Mazda Gen-1 Public CAN HUD display config/status (`0x0124`, `0x0134`, `0x0115`, `0x0161`,
//! `0x0177`, `0x0178`) and HEC/RBCM/SSU/FSC2 customized vehicle settings (`0x0139`, `0x013A`,
//! `0x013B`, `0x013F`, `0x016E`) decoders + owning [`Hud0134CapsTracker`].

use super::wire::{decode_amp_bool_flag, parse_continuation_pid_mask};
use mzd_protocol::{VehicleCapabilitiesEvent, VEH_CAP_BLK_HEC_0134, VEH_CAP_FEAT_HUD_ACTIVE};
use mzdd_core::bus::{EcoBusDelta, HwBusEvent, VehicleSettingsBusDelta};

/// Decode Mazda Gen-1 Public CAN `0x0124` (`MSG_HEC_DISP_CONFIG`, 2-byte continuation PID mask).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HecDispConfigFrame {
    pub dist_unit_cfg: Option<u8>,
    pub dist_unit_actl: Option<u8>,
    pub temp_unit_cfg: Option<u8>,
    pub temp_unit_actl: Option<u8>,
    pub avg_fuel_rst_hec: Option<bool>,
    pub hud_height_raw: Option<u8>,
    pub hud_equipped: Option<bool>,
    pub cluster_avg_fuel_raw: Option<u16>,
    pub hud_version_status: Option<u8>,
    pub hud_rotation_raw: Option<u8>,
}

impl HecDispConfigFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        const BIT_WIDTHS: [usize; 13] = [1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 1, 1, 1];
        let (mask, mut idx) = parse_continuation_pid_mask(payload)?;
        if mask == 0 {
            return None;
        }
        let mut out = Self::default();
        for (bit, &width) in BIT_WIDTHS.iter().enumerate() {
            if (mask & (1u16 << bit)) != 0 {
                let slice = payload.get(idx..idx + width)?;
                idx += width;
                match bit {
                    1 => out.dist_unit_cfg = (slice[0] <= 2).then_some(slice[0]),
                    2 => out.dist_unit_actl = (slice[0] != 0xff).then_some(slice[0]),
                    3 => out.temp_unit_cfg = (slice[0] <= 2).then_some(slice[0]),
                    4 => out.temp_unit_actl = (slice[0] != 0xff).then_some(slice[0]),
                    5 => out.avg_fuel_rst_hec = decode_amp_bool_flag(slice[0]),
                    6 => out.hud_height_raw = (1..=27).contains(&slice[0]).then_some(slice[0]),
                    7 => out.hud_equipped = decode_amp_bool_flag(slice[0]),
                    9 => {
                        let v = u16::from_le_bytes([slice[0], slice[1]]);
                        out.cluster_avg_fuel_raw = (v != 0xffff).then_some(v);
                    }
                    11 => out.hud_version_status = (slice[0] != 0xff).then_some(slice[0]),
                    12 => out.hud_rotation_raw = (slice[0] <= 6).then_some(slice[0]),
                    _ => {}
                }
            }
        }
        if out.dist_unit_cfg.is_none()
            && out.dist_unit_actl.is_none()
            && out.temp_unit_cfg.is_none()
            && out.temp_unit_actl.is_none()
            && out.avg_fuel_rst_hec.is_none()
            && out.hud_height_raw.is_none()
            && out.hud_equipped.is_none()
            && out.cluster_avg_fuel_raw.is_none()
            && out.hud_version_status.is_none()
            && out.hud_rotation_raw.is_none()
        {
            return None;
        }
        Some(out)
    }
}

/// Decode Mazda Gen-1 Public CAN `0x0134` (`MSG_HEC_DISP_STATUS`, 2-byte continuation PID mask).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HecDispStatusFrame {
    pub hud_active: Option<bool>,
    pub hud_type: Option<u8>,
    pub fuel_unit_cfg: Option<u8>,
}

impl HecDispStatusFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let (mask, mut idx) = parse_continuation_pid_mask(payload)?;
        if mask == 0 {
            return None;
        }
        let mut out = Self::default();
        for bit in 0u16..12 {
            if (mask & (1u16 << bit)) != 0 {
                let val = *payload.get(idx)?;
                idx += 1;
                match bit {
                    8 => out.hud_active = decode_amp_bool_flag(val),
                    9 => out.hud_type = (val != 0xff).then_some(val),
                    11 => out.fuel_unit_cfg = (val != 0xff).then_some(val),
                    _ => {}
                }
            }
        }
        if out.hud_active.is_none() && out.hud_type.is_none() && out.fuel_unit_cfg.is_none() {
            return None;
        }
        Some(out)
    }
}

/// Fail-closed owning tracker for `0x0134` (`MSG_HEC_DISP_STATUS`) `VEH_CAP_BLK_HEC_0134`:
/// emits capability delta strictly once BOTH `hud_active` and `hud_type` have been observed
/// non-SNA across full or complementary sparse frames.
#[derive(Debug, Default)]
pub(super) struct Hud0134CapsTracker {
    active: Option<bool>,
    hud_type: Option<u8>,
}

impl Hud0134CapsTracker {
    pub(super) fn observe(&mut self, payload: &[u8], out: &mut Vec<HwBusEvent>) {
        let Some(st) = HecDispStatusFrame::decode(payload) else {
            return;
        };
        if st.hud_active.is_some() || st.hud_type.is_some() {
            out.push(HwBusEvent::HudEquipment {
                equipped: None,
                active: st.hud_active,
                hud_type: st.hud_type,
                version_status: None,
                dist_unit_cfg: None,
            });
        }
        if st.fuel_unit_cfg.is_some() {
            out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
                fuel_unit_cfg: st.fuel_unit_cfg,
                ..EcoBusDelta::default()
            }));
        }
        if st.hud_active.is_some() || st.hud_type.is_some() {
            if let Some(active) = st.hud_active {
                self.active = Some(active);
            }
            if let Some(hud_type) = st.hud_type {
                self.hud_type = Some(hud_type);
            }
            out.push(HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
                hud_active: st.hud_active,
                hud_type: st.hud_type,
                ..VehicleSettingsBusDelta::default()
            }));
            if let (Some(active), Some(hud_type)) = (self.active, self.hud_type) {
                out.push(HwBusEvent::VehicleCapabilitiesUpdate(
                    VehicleCapabilitiesEvent {
                        observed_blocks_mask: VEH_CAP_BLK_HEC_0134,
                        feature_flags: if active { VEH_CAP_FEAT_HUD_ACTIVE } else { 0 },
                        hud_type,
                        ..VehicleCapabilitiesEvent::default()
                    },
                ));
            }
        }
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0139` (`MSG_HEC_CUSTOMISED_1`, 2B cont mask `ff 7f`, 16 B).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HecCustomised1Frame {
    pub trip_reset_sync_mode: Option<u8>,
    pub headlight_on_warn_vol: Option<u8>,
    pub ldws_alert_sound: Option<u8>,
    pub turn_signal_vol: Option<u8>,
    pub ldws_vol: Option<u8>,
    pub bsm_vol: Option<u8>,
    pub fuel_trip_a_sync: Option<u8>,
    pub afs_enabled: Option<u8>,
}

impl HecCustomised1Frame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let (mask, mut idx) = parse_continuation_pid_mask(payload)?;
        if mask == 0 {
            return None;
        }
        let mut out = Self::default();
        for bit in 0u16..14 {
            if (mask & (1u16 << bit)) != 0 {
                let v = *payload.get(idx)?;
                idx += 1;
                match bit {
                    1 => out.headlight_on_warn_vol = Some(v),
                    2 => out.ldws_alert_sound = Some(v),
                    3 => out.turn_signal_vol = Some(v),
                    6 => out.ldws_vol = Some(v),
                    7 => out.bsm_vol = Some(v),
                    9 => {
                        out.fuel_trip_a_sync = Some(v);
                        if v <= 2 {
                            out.trip_reset_sync_mode = Some(v);
                        }
                    }
                    12 => out.afs_enabled = Some(v),
                    _ => {}
                }
            }
        }
        if out.trip_reset_sync_mode.is_none()
            && out.headlight_on_warn_vol.is_none()
            && out.ldws_alert_sound.is_none()
            && out.turn_signal_vol.is_none()
            && out.ldws_vol.is_none()
            && out.bsm_vol.is_none()
            && out.fuel_trip_a_sync.is_none()
            && out.afs_enabled.is_none()
        {
            return None;
        }
        Some(out)
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x013A` (`MSG_RBCM_CUSTOMISED`, 15 B, `payload[1..=14]`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RbcmCustomisedFrame {
    pub at5_door_lock: u8,
    pub int_light_timeout: u8,
    pub int_light_door_open: u8,
    pub headlight_off_timer: u8,
    pub three_blink: u8,
    pub rain_wipers: u8,
    pub auto_headlight_sens: u8,
    pub drl_enabled: u8,
    pub mt_door_lock: u8,
    pub coming_home_light: u8,
    pub leaving_home_light: u8,
    pub at6_door_lock: u8,
}

impl RbcmCustomisedFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() < 15 || (payload[0] & 0x01) == 0 {
            return None;
        }
        Some(Self {
            at5_door_lock: payload[1],
            int_light_timeout: payload[2],
            int_light_door_open: payload[3],
            headlight_off_timer: payload[4],
            three_blink: payload[5],
            rain_wipers: payload[6],
            auto_headlight_sens: payload[7],
            drl_enabled: payload[8],
            mt_door_lock: payload[9],
            coming_home_light: payload[11],
            leaving_home_light: payload[12],
            at6_door_lock: payload[13],
        })
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x013B` (`MSG_SSU_CUSTOMISED`, 5 B, `payload[1..=4]`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SsuCustomisedFrame {
    pub walk_away_lock: u8,
    pub auto_relock_time: u8,
    pub keyless_unlock_mode: u8,
    pub keyless_beep_vol: u8,
}

impl SsuCustomisedFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() < 5 || payload[0] == 0 {
            return None;
        }
        Some(Self {
            walk_away_lock: payload[1],
            auto_relock_time: payload[2],
            keyless_unlock_mode: payload[3],
            keyless_beep_vol: payload[4],
        })
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x016E` (`MSG_HEC_CUSTOMISED_2`, 1B mask, `b1:0xD919` 6 B).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HecCustomised2Frame {
    pub bsm_enabled: u8,
}

impl HecCustomised2Frame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x80) != 0 || (mask & 0x02) == 0 {
            return None;
        }
        let off = 1 + if (mask & 0x01) != 0 { 10 } else { 0 };
        if payload.len() < off + 6 {
            return None;
        }
        Some(Self {
            bsm_enabled: payload[off + 5],
        })
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x013F` (`MSG_FSC2_CUSTOMISED`, 3 B, `PID 0xFE78`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Fsc2CustomisedFrame {
    pub hbc_enabled: u8,
    pub hbc_sens: u8,
}

impl Fsc2CustomisedFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() < 3 || (payload[0] & 0x01) == 0 {
            return None;
        }
        Some(Self {
            hbc_enabled: payload[1],
            hbc_sens: payload[2],
        })
    }
}

pub(super) fn rx_hec_disp_config(p: &[u8], out: &mut Vec<HwBusEvent>) {
    let Some(cfg) = HecDispConfigFrame::decode(p) else {
        return;
    };
    if cfg.hud_equipped.is_some() || cfg.hud_version_status.is_some() || cfg.dist_unit_cfg.is_some()
    {
        out.push(HwBusEvent::HudEquipment {
            equipped: cfg.hud_equipped,
            active: None,
            hud_type: None,
            version_status: cfg.hud_version_status,
            dist_unit_cfg: cfg.dist_unit_cfg,
        });
    }
    let eco = EcoBusDelta {
        dist_unit_cfg: cfg.dist_unit_cfg,
        avg_fuel_rst_hec: cfg.avg_fuel_rst_hec,
        cluster_avg_fuel_raw: cfg.cluster_avg_fuel_raw,
        ..EcoBusDelta::default()
    };
    if !eco.is_empty() {
        out.push(HwBusEvent::EcoUpdate(eco));
    }
    let vs = VehicleSettingsBusDelta {
        dist_unit_cfg: cfg.dist_unit_cfg,
        dist_unit_actl: cfg.dist_unit_actl,
        temp_unit_cfg: cfg.temp_unit_cfg,
        temp_unit_actl: cfg.temp_unit_actl,
        hud_height_raw: cfg.hud_height_raw,
        hud_rotation_raw: cfg.hud_rotation_raw,
        ..VehicleSettingsBusDelta::default()
    };
    if !vs.is_empty() {
        out.push(HwBusEvent::VehicleSettingsRx(vs));
    }
}

pub(super) fn rx_hec_customised_1(p: &[u8], out: &mut Vec<HwBusEvent>) {
    let Some(hc) = HecCustomised1Frame::decode(p) else {
        return;
    };
    if let Some(mode) = hc.trip_reset_sync_mode {
        out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
            trip_reset_sync_mode: Some(mode),
            ..EcoBusDelta::default()
        }));
    }
    let vs = VehicleSettingsBusDelta {
        hec_headlight_on_warn_vol: hc.headlight_on_warn_vol,
        hec_ldws_alert_sound: hc.ldws_alert_sound,
        hec_turn_signal_vol: hc.turn_signal_vol,
        hec_ldws_vol: hc.ldws_vol,
        hec_bsm_vol: hc.bsm_vol,
        hec_fuel_trip_a_sync: hc.fuel_trip_a_sync,
        hec_afs_enabled: hc.afs_enabled,
        ..VehicleSettingsBusDelta::default()
    };
    if !vs.is_empty() {
        out.push(HwBusEvent::VehicleSettingsRx(vs));
    }
}

pub(super) fn rx_rbcm_customised(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(r) = RbcmCustomisedFrame::decode(p) {
        out.push(HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
            rbcm_at5_door_lock: Some(r.at5_door_lock),
            rbcm_int_light_timeout: Some(r.int_light_timeout),
            rbcm_int_light_door_open: Some(r.int_light_door_open),
            rbcm_headlight_off_timer: Some(r.headlight_off_timer),
            rbcm_three_blink: Some(r.three_blink),
            rbcm_rain_wipers: Some(r.rain_wipers),
            rbcm_auto_headlight_sens: Some(r.auto_headlight_sens),
            rbcm_drl_enabled: Some(r.drl_enabled),
            rbcm_mt_door_lock: Some(r.mt_door_lock),
            rbcm_coming_home_light: Some(r.coming_home_light),
            rbcm_leaving_home_light: Some(r.leaving_home_light),
            rbcm_at6_door_lock: Some(r.at6_door_lock),
            ..VehicleSettingsBusDelta::default()
        }));
    }
}

pub(super) fn rx_ssu_customised(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(s) = SsuCustomisedFrame::decode(p) {
        out.push(HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
            ssu_walk_away_lock: Some(s.walk_away_lock),
            ssu_auto_relock_time: Some(s.auto_relock_time),
            ssu_keyless_unlock_mode: Some(s.keyless_unlock_mode),
            ssu_keyless_beep_vol: Some(s.keyless_beep_vol),
            ..VehicleSettingsBusDelta::default()
        }));
    }
}

pub(super) fn rx_hec_customised_2(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(h2) = HecCustomised2Frame::decode(p) {
        out.push(HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
            hec_bsm_enabled: Some(h2.bsm_enabled),
            ..VehicleSettingsBusDelta::default()
        }));
    }
}

pub(super) fn rx_fsc2_customised(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(f2) = Fsc2CustomisedFrame::decode(p) {
        out.push(HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
            fsc_hbc_enabled: Some(f2.hbc_enabled),
            ..VehicleSettingsBusDelta::default()
        }));
    }
}

pub(super) fn rx_hud_tilt_status(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(&v) = p.first() {
        if (1..=27).contains(&v) {
            out.push(HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
                hud_height_raw: Some(v),
                ..VehicleSettingsBusDelta::default()
            }));
        }
    }
}

pub(super) fn rx_hud_brightness_status(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(&v) = p.first() {
        if v <= 40 {
            out.push(HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
                hud_brightness_raw: Some(v),
                ..VehicleSettingsBusDelta::default()
            }));
        }
    }
}

pub(super) fn rx_hud_calibration_status(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(&v) = p.first() {
        if v <= 4 {
            out.push(HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
                hud_calibration_raw: Some(v),
                ..VehicleSettingsBusDelta::default()
            }));
        }
    }
}

pub(super) fn rx_hud_auto_bright_status(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(&v) = p.first() {
        if v <= 1 {
            out.push(HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
                hud_auto_brightness_raw: Some(v),
                ..VehicleSettingsBusDelta::default()
            }));
        }
    }
}
