// SPDX-License-Identifier: GPL-3.0-or-later
//! Mazda Gen-1 Public CAN i-ELOOP, DC-DC, regenerative braking, i-stop (SISS), and cylinder
//! deactivation RX decoders (`0x0108`, `0x0112`, `0x0147`, `0x0149`, `0x0153`, `0x0159`, `0x0175`,
//! `0x0179`).

use super::wire::{decode_amp_bool_flag, parse_continuation_pid_mask};
use mzdd_core::bus::{EcoBusDelta, HwBusEvent};

/// Decoded Mazda Gen-1 Public CAN `0x0147` (`MSG_IELOOP_BARS`, 1B mask `0x07`, 4 B).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IeloopBarsFrame {
    pub regen_bar_lvl: Option<u8>,
    pub cap_charge_bar_lvl: Option<u8>,
    pub cap_to_elec_active: Option<u8>,
}

impl IeloopBarsFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x80) != 0 || (mask & 0x07) == 0 {
            return None;
        }
        let mut idx = 1usize;
        let mut out = Self::default();
        for bit in 0u8..3 {
            if (mask & (1u8 << bit)) != 0 {
                let val = *payload.get(idx)?;
                idx += 1;
                match bit {
                    0 if val <= 15 => out.regen_bar_lvl = Some(val),
                    1 if val <= 15 => out.cap_charge_bar_lvl = Some(val),
                    2 if val <= 1 => out.cap_to_elec_active = Some(val),
                    _ => {}
                }
            }
        }
        if out.regen_bar_lvl.is_none()
            && out.cap_charge_bar_lvl.is_none()
            && out.cap_to_elec_active.is_none()
        {
            return None;
        }
        Some(out)
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0149` (`MSG_IELOOP_TOTALS`, 1B mask `0x0F`, 9 B = 4 × u16 LE).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IeloopTotalsFrame {
    pub svd_fuel_rate_raw: Option<u16>,
    pub svd_fuel_ieloop_raw: Option<u16>,
    pub regen_power_iel_raw: Option<u16>,
    pub elec_load_iel_raw: Option<u16>,
}

impl IeloopTotalsFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x80) != 0 || (mask & 0x0f) == 0 {
            return None;
        }
        let mut idx = 1usize;
        let mut out = Self::default();
        for bit in 0u8..4 {
            if (mask & (1u8 << bit)) != 0 {
                let slice = payload.get(idx..idx + 2)?;
                idx += 2;
                let v = u16::from_le_bytes([slice[0], slice[1]]);
                match bit {
                    0 => out.svd_fuel_rate_raw = Some(v),
                    1 => out.svd_fuel_ieloop_raw = Some(v),
                    2 => out.regen_power_iel_raw = Some(v),
                    3 => out.elec_load_iel_raw = Some(v),
                    _ => {}
                }
            }
        }
        Some(out)
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0179` (`MSG_IELOOP_FLOW`, 1B mask `0x01`, 3 B).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IeloopFlowFrame {
    pub energy_flow_state: Option<u8>,
    pub cap_soc_level: Option<u8>,
}

impl IeloopFlowFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x80) != 0 || (mask & 0x01) == 0 || payload.len() < 3 {
            return None;
        }
        let energy_flow_state = (payload[1] <= 15).then_some(payload[1]);
        let cap_soc_level = (payload[2] <= 8).then_some(payload[2]);
        if energy_flow_state.is_none() && cap_soc_level.is_none() {
            return None;
        }
        Some(Self {
            energy_flow_state,
            cap_soc_level,
        })
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0112` (`MSG_REGEN_CONTROL`, 1B mask, `b1:0xDC11` 5 B).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegenControlFrame {
    pub regen_ctl_stat: Option<u8>,
    pub cap_soc_pct_warn: Option<u8>,
}

impl RegenControlFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x80) != 0 || (mask & 0x02) == 0 {
            return None;
        }
        let off = 1 + usize::from((mask & 0x01) != 0);
        if payload.len() < off + 5 {
            return None;
        }
        let regen_ctl_stat = (payload[off] != 0xff).then_some(payload[off]);
        let cap_soc_pct_warn = (payload[off + 1] <= 100).then_some(payload[off + 1]);
        if regen_ctl_stat.is_none() && cap_soc_pct_warn.is_none() {
            return None;
        }
        Some(Self {
            regen_ctl_stat,
            cap_soc_pct_warn,
        })
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0153` (`MSG_DCDC_CONTROL`, CAN `0x20A`, 13 B with
/// 2-byte continuation mask `[0xFF, 0x0F]` -> 11 × 1-byte fields `bit 0..=10`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DcdcControlFrame {
    pub forced_termination: Option<bool>,
    pub dcdc_ctl_start: Option<bool>,
    pub dir_cnnct_rly: Option<bool>,
    pub rstrt_swtch_ctl: Option<bool>,
    pub dcdc_out_u_rq: Option<u8>,
    pub capa_dchrg_rq: Option<bool>,
    pub dcdc_soc_chrg_over_u_rq: Option<u8>,
}

impl DcdcControlFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let (mask, mut idx) = parse_continuation_pid_mask(payload)?;
        if mask == 0 {
            return None;
        }
        let mut out = Self::default();
        for bit in 0u16..11 {
            if (mask & (1u16 << bit)) != 0 {
                let val = *payload.get(idx)?;
                idx += 1;
                match bit {
                    0 => out.forced_termination = decode_amp_bool_flag(val),
                    1 => out.dcdc_ctl_start = decode_amp_bool_flag(val),
                    2 => out.dir_cnnct_rly = decode_amp_bool_flag(val),
                    3 => out.rstrt_swtch_ctl = decode_amp_bool_flag(val),
                    4 => out.dcdc_out_u_rq = (val != 0xff).then_some(val),
                    5 => out.capa_dchrg_rq = decode_amp_bool_flag(val),
                    10 => out.dcdc_soc_chrg_over_u_rq = (val != 0xff).then_some(val),
                    _ => {}
                }
            }
        }
        if out.forced_termination.is_none()
            && out.dcdc_ctl_start.is_none()
            && out.dir_cnnct_rly.is_none()
            && out.rstrt_swtch_ctl.is_none()
            && out.dcdc_out_u_rq.is_none()
            && out.capa_dchrg_rq.is_none()
            && out.dcdc_soc_chrg_over_u_rq.is_none()
        {
            return None;
        }
        Some(out)
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0108` (`MSG_EATC_SIS_GROUP`, strictly `mask=0x01` 8 B SISS).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SissStatusFrame {
    pub siss_status: u8,
    pub lamp_green: bool,
    pub lamp_amber: bool,
    pub siss_engine_state: u8,
    pub deny_dpf: bool,
    pub deny_nrange: bool,
}

impl SissStatusFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x80) != 0 || (mask & 0x01) == 0 || payload.len() < 8 {
            return None;
        }
        Some(Self {
            siss_status: payload[1],
            lamp_green: payload[3] != 0,
            lamp_amber: payload[4] != 0,
            siss_engine_state: payload[5],
            deny_dpf: payload[6] != 0,
            deny_nrange: payload[7] != 0,
        })
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0159` (`MSG_SISS_GROUP`, 2B cont mask `ff 1f`, 15 B).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SissGroupFrame {
    pub deny_batt: Option<bool>,
    pub deny_ac: Option<bool>,
    pub deny_key_cabin: Option<bool>,
    pub deny_steer: Option<bool>,
    pub deny_brake: Option<bool>,
    pub pt_ready: Option<bool>,
    pub ready: Option<bool>,
}

impl SissGroupFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        const BIT_WIDTHS: [usize; 12] = [1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 1];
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
                    2 => out.deny_batt = decode_amp_bool_flag(slice[0]),
                    4 => out.deny_ac = decode_amp_bool_flag(slice[0]),
                    5 => out.deny_key_cabin = decode_amp_bool_flag(slice[0]),
                    6 => out.deny_steer = decode_amp_bool_flag(slice[0]),
                    7 => out.deny_brake = decode_amp_bool_flag(slice[0]),
                    8 => out.pt_ready = decode_amp_bool_flag(slice[0]),
                    11 => out.ready = decode_amp_bool_flag(slice[0]),
                    _ => {}
                }
            }
        }
        if out.deny_batt.is_none()
            && out.deny_ac.is_none()
            && out.deny_key_cabin.is_none()
            && out.deny_steer.is_none()
            && out.deny_brake.is_none()
            && out.pt_ready.is_none()
            && out.ready.is_none()
        {
            return None;
        }
        Some(out)
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0175` (`MSG_IDM_CYL_STATE`, 1B mask, `b1:0xD802` 3 B packed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdmCylStateFrame {
    pub siss_engine_state: Option<u8>,
    pub cyl_state: Option<u8>,
}

impl IdmCylStateFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x80) != 0 || (mask & 0x02) == 0 {
            return None;
        }
        let off = 1 + usize::from((mask & 0x01) != 0);
        if payload.len() < off + 3 {
            return None;
        }
        let siss_engine_state = (payload[off + 1] != 0xff).then_some(payload[off + 1]);
        let cyl_state = (payload[off + 2] <= 3).then_some(payload[off + 2]);
        if siss_engine_state.is_none() && cyl_state.is_none() {
            return None;
        }
        Some(Self {
            siss_engine_state,
            cyl_state,
        })
    }
}

pub(super) fn rx_siss_status(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(siss) = SissStatusFrame::decode(p) {
        out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
            siss_status: Some(siss.siss_status),
            siss_engine_state: Some(siss.siss_engine_state),
            istop_lamp_green: Some(siss.lamp_green),
            istop_lamp_amber: Some(siss.lamp_amber),
            istop_deny_dpf: Some(siss.deny_dpf),
            istop_deny_nrange: Some(siss.deny_nrange),
            ..EcoBusDelta::default()
        }));
    }
}

pub(super) fn rx_regen_control(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(rc) = RegenControlFrame::decode(p) {
        out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
            regen_ctl_stat: rc.regen_ctl_stat,
            cap_soc_pct_warn: rc.cap_soc_pct_warn,
            ..EcoBusDelta::default()
        }));
    }
}

pub(super) fn rx_ieloop_bars(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(bars) = IeloopBarsFrame::decode(p) {
        out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
            regen_bar_lvl: bars.regen_bar_lvl,
            cap_charge_bar_lvl: bars.cap_charge_bar_lvl,
            cap_to_elec_active: bars.cap_to_elec_active,
            ..EcoBusDelta::default()
        }));
    }
}

pub(super) fn rx_ieloop_totals(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(tot) = IeloopTotalsFrame::decode(p) {
        out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
            svd_fuel_rate_raw: tot.svd_fuel_rate_raw,
            svd_fuel_ieloop_raw: tot.svd_fuel_ieloop_raw,
            regen_power_iel_raw: tot.regen_power_iel_raw,
            elec_load_iel_raw: tot.elec_load_iel_raw,
            is_continuous_tick: true,
            ..EcoBusDelta::default()
        }));
    }
}

pub(super) fn rx_dcdc_control(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(dcdc) = DcdcControlFrame::decode(p) {
        out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
            dcdc_forced_term: dcdc.forced_termination,
            dcdc_ctl_start: dcdc.dcdc_ctl_start,
            dcdc_dir_cnnct_rly: dcdc.dir_cnnct_rly,
            dcdc_rstrt_swtch: dcdc.rstrt_swtch_ctl,
            dcdc_out_u_rq: dcdc.dcdc_out_u_rq,
            dcdc_capa_dchrg: dcdc.capa_dchrg_rq,
            dcdc_soc_chrg_over_u_rq: dcdc.dcdc_soc_chrg_over_u_rq,
            is_continuous_tick: true,
            ..EcoBusDelta::default()
        }));
    }
}

pub(super) fn rx_siss_group(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(sg) = SissGroupFrame::decode(p) {
        out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
            istop_deny_batt: sg.deny_batt,
            istop_deny_ac: sg.deny_ac,
            istop_deny_key_cabin: sg.deny_key_cabin,
            istop_deny_steer: sg.deny_steer,
            istop_deny_brake: sg.deny_brake,
            istop_pt_ready: sg.pt_ready,
            istop_ready: sg.ready,
            ..EcoBusDelta::default()
        }));
    }
}

pub(super) fn rx_idm_cyl_state(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(cyl) = IdmCylStateFrame::decode(p) {
        out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
            siss_engine_state: cyl.siss_engine_state,
            cyl_state: cyl.cyl_state,
            ..EcoBusDelta::default()
        }));
    }
}

pub(super) fn rx_ieloop_flow(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(fl) = IeloopFlowFrame::decode(p) {
        out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
            energy_flow_state: fl.energy_flow_state,
            cap_soc_level: fl.cap_soc_level,
            ..EcoBusDelta::default()
        }));
    }
}
