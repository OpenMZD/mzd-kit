// SPDX-License-Identifier: GPL-3.0-or-later
//! Domain-scoped VIP/CAN delta application helpers for [`EcoMaintenanceState`].

use super::{EcoMaintenanceState, EcoStepOutput, CAP_SOC_LEVEL_KEEP_PRIOR};
use crate::bus::EcoBusDelta;
use mzd_protocol::{
    DCDC_FLAG_CAPA_DCHRG, DCDC_FLAG_CTL_START, DCDC_FLAG_DIR_CNNCT_RLY, DCDC_FLAG_FORCED_TERM,
    DCDC_FLAG_RSTRT_SWTCH, EEM_VALID_CLUSTER_AVG, EEM_VALID_CYL_DEACT, EEM_VALID_DCDC,
    EEM_VALID_EQUIP_FLAGS, EEM_VALID_FUEL_EQUIP, EEM_VALID_IELOOP_BARS, EEM_VALID_IELOOP_FLOW,
    EEM_VALID_IELOOP_TOTALS, EEM_VALID_IELOOP_WARN, EEM_VALID_ISTOP_READINESS,
    EEM_VALID_ISTOP_STATE, EEM_VALID_REGEN_EQUIP, EEM_VALID_UNITS, ISTOP_FLAG_DENY_AC,
    ISTOP_FLAG_DENY_BATT, ISTOP_FLAG_DENY_BRAKE, ISTOP_FLAG_DENY_DPF, ISTOP_FLAG_DENY_KEY_CABIN,
    ISTOP_FLAG_DENY_NRANGE, ISTOP_FLAG_DENY_STEER, ISTOP_FLAG_HEC_AVG_RESET, ISTOP_FLAG_LAMP_AMBER,
    ISTOP_FLAG_LAMP_GREEN, ISTOP_FLAG_PT_READY, ISTOP_FLAG_READY,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DcdcDiscreteKey {
    flags: u8,
    soc_chrg_over_u_rq: u8,
    valid_bit: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct EcoFlightKey {
    energy_flow_state: u8,
    regen_type: u8,
    bisg_type: u8,
    fuel_type: u8,
    istop_ready_bit: u16,
    dcdc_flags: u8,
    dcdc_soc_chrg_over_u_rq: u8,
    regen_ctl_stat: u8,
    discrete_valid_mask: u32,
}

impl EcoMaintenanceState {
    pub(super) fn dcdc_discrete_key(&self) -> DcdcDiscreteKey {
        DcdcDiscreteKey {
            flags: self.eco.dcdc_flags,
            soc_chrg_over_u_rq: self.eco.dcdc_soc_chrg_over_u_rq,
            valid_bit: self.eco.valid_mask & EEM_VALID_DCDC,
        }
    }

    pub(super) fn eco_flight_key(&self) -> EcoFlightKey {
        EcoFlightKey {
            energy_flow_state: self.eco.energy_flow_state,
            regen_type: self.eco.regen_type,
            bisg_type: self.eco.bisg_type,
            fuel_type: self.eco.fuel_type,
            istop_ready_bit: self.eco.istop_flags & ISTOP_FLAG_READY,
            dcdc_flags: self.eco.dcdc_flags,
            dcdc_soc_chrg_over_u_rq: self.eco.dcdc_soc_chrg_over_u_rq,
            regen_ctl_stat: self.eco.regen_ctl_stat,
            discrete_valid_mask: self.eco.valid_mask
                & (EEM_VALID_IELOOP_FLOW
                    | EEM_VALID_EQUIP_FLAGS
                    | EEM_VALID_REGEN_EQUIP
                    | EEM_VALID_FUEL_EQUIP
                    | EEM_VALID_DCDC
                    | EEM_VALID_ISTOP_READINESS),
        }
    }

    pub(super) fn apply_cluster_and_ieloop_delta(&mut self, delta: &EcoBusDelta) {
        if let Some(avg) = delta.cluster_avg_fuel_raw {
            self.eco.cluster_avg_fuel_raw = avg;
            self.eco.valid_mask |= EEM_VALID_CLUSTER_AVG;
        }
        if let Some(rst) = delta.avg_fuel_rst_hec {
            set_flag_u16(&mut self.eco.istop_flags, ISTOP_FLAG_HEC_AVG_RESET, rst);
        }
        if let Some(dist_u) = delta.dist_unit_cfg {
            self.eco.dist_unit_cfg = dist_u;
            self.eco.valid_mask |= EEM_VALID_UNITS;
        }
        if let Some(fuel_u) = delta.fuel_unit_cfg {
            self.eco.fuel_unit_cfg = fuel_u;
            self.eco.valid_mask |= EEM_VALID_UNITS;
        }

        if delta.regen_bar_lvl.is_some()
            || delta.cap_charge_bar_lvl.is_some()
            || delta.cap_to_elec_active.is_some()
        {
            if let Some(v) = delta.regen_bar_lvl {
                self.eco.regen_bar_lvl = v;
            }
            if let Some(v) = delta.cap_charge_bar_lvl {
                self.eco.cap_charge_bar_lvl = v;
            }
            if let Some(v) = delta.cap_to_elec_active {
                self.eco.cap_to_elec_active = v;
            }
            self.eco.valid_mask |= EEM_VALID_IELOOP_BARS;
        }

        if delta.svd_fuel_rate_raw.is_some()
            || delta.svd_fuel_ieloop_raw.is_some()
            || delta.regen_power_iel_raw.is_some()
            || delta.elec_load_iel_raw.is_some()
        {
            if let Some(v) = delta.svd_fuel_rate_raw {
                self.eco.svd_fuel_rate_raw = v;
            }
            if let Some(v) = delta.svd_fuel_ieloop_raw {
                self.eco.svd_fuel_ieloop_raw = v;
            }
            if let Some(v) = delta.regen_power_iel_raw {
                self.eco.regen_power_iel_raw = v;
            }
            if let Some(v) = delta.elec_load_iel_raw {
                self.eco.elec_load_iel_raw = v;
            }
            self.eco.valid_mask |= EEM_VALID_IELOOP_TOTALS;
        }

        if delta.energy_flow_state.is_some() || delta.cap_soc_level.is_some() {
            let had_flow = (self.eco.valid_mask & EEM_VALID_IELOOP_FLOW) != 0;
            if let Some(v) = delta.energy_flow_state {
                self.eco.energy_flow_state = v;
            }
            if let Some(v) = delta.cap_soc_level {
                // `CAP_SocLevel == 8` is the keep-prior sentinel: preserve an already observed
                // SOC level rather than clobbering it with `8`.
                if v != CAP_SOC_LEVEL_KEEP_PRIOR || !had_flow {
                    self.eco.cap_soc_level = v;
                }
            }
            self.eco.valid_mask |= EEM_VALID_IELOOP_FLOW;
        }

        if let Some(ctl) = delta.regen_ctl_stat {
            if (self.eco.valid_mask & EEM_VALID_IELOOP_WARN) == 0
                && delta.cap_soc_pct_warn.is_none()
            {
                // Avoid fabricating `0%` capacitor SOC when `0x0112` carries `regen_ctl_stat`
                // while `CapaSOC_Pc_Actl` is still SNA (`0xFF`).
                self.eco.cap_soc_pct_warn = 0xFF;
            }
            self.eco.regen_ctl_stat = ctl;
            self.eco.valid_mask |= EEM_VALID_IELOOP_WARN;
        }
        if let Some(soc_pct) = delta.cap_soc_pct_warn {
            self.eco.cap_soc_pct_warn = soc_pct;
            self.eco.valid_mask |= EEM_VALID_IELOOP_WARN;
        }
    }

    pub(super) fn apply_dcdc_delta(&mut self, delta: &EcoBusDelta) {
        let mut saw_dcdc = false;
        for (bit, value) in [
            (DCDC_FLAG_FORCED_TERM, delta.dcdc_forced_term),
            (DCDC_FLAG_CTL_START, delta.dcdc_ctl_start),
            (DCDC_FLAG_DIR_CNNCT_RLY, delta.dcdc_dir_cnnct_rly),
            (DCDC_FLAG_RSTRT_SWTCH, delta.dcdc_rstrt_swtch),
            (DCDC_FLAG_CAPA_DCHRG, delta.dcdc_capa_dchrg),
        ] {
            if let Some(v) = value {
                set_flag_u8(&mut self.eco.dcdc_flags, bit, v);
                saw_dcdc = true;
            }
        }
        if let Some(v) = delta.dcdc_out_u_rq {
            self.eco.dcdc_out_u_rq = v;
            saw_dcdc = true;
        }
        if let Some(v) = delta.dcdc_soc_chrg_over_u_rq {
            self.eco.dcdc_soc_chrg_over_u_rq = v;
            saw_dcdc = true;
        }
        if saw_dcdc {
            self.eco.valid_mask |= EEM_VALID_DCDC;
        }
    }

    pub(super) fn apply_istop_and_cyl_delta(&mut self, delta: &EcoBusDelta) {
        let mut saw_istop_state = false;
        if let Some(v) = delta.siss_status {
            self.eco.siss_status = v;
            saw_istop_state = true;
        }
        for (bit, value) in [
            (ISTOP_FLAG_LAMP_GREEN, delta.istop_lamp_green),
            (ISTOP_FLAG_LAMP_AMBER, delta.istop_lamp_amber),
            (ISTOP_FLAG_DENY_DPF, delta.istop_deny_dpf),
            (ISTOP_FLAG_DENY_NRANGE, delta.istop_deny_nrange),
        ] {
            if let Some(v) = value {
                set_flag_u16(&mut self.eco.istop_flags, bit, v);
                saw_istop_state = true;
            }
        }
        if let Some(v) = delta.siss_engine_state {
            self.eco.siss_engine_state = v;
            if delta.cyl_state.is_none() {
                saw_istop_state = true;
            }
        }
        if saw_istop_state {
            self.eco.valid_mask |= EEM_VALID_ISTOP_STATE;
        }

        let mut saw_readiness = false;
        for (bit, value) in [
            (ISTOP_FLAG_READY, delta.istop_ready),
            (ISTOP_FLAG_PT_READY, delta.istop_pt_ready),
            (ISTOP_FLAG_DENY_BATT, delta.istop_deny_batt),
            (ISTOP_FLAG_DENY_AC, delta.istop_deny_ac),
            (ISTOP_FLAG_DENY_KEY_CABIN, delta.istop_deny_key_cabin),
            (ISTOP_FLAG_DENY_STEER, delta.istop_deny_steer),
            (ISTOP_FLAG_DENY_BRAKE, delta.istop_deny_brake),
        ] {
            if let Some(v) = value {
                set_flag_u16(&mut self.eco.istop_flags, bit, v);
                saw_readiness = true;
            }
        }
        if saw_readiness {
            self.eco.valid_mask |= EEM_VALID_ISTOP_READINESS;
        }

        if let Some(cyl) = delta.cyl_state {
            self.eco.cyl_state = cyl;
            self.eco.valid_mask |= EEM_VALID_CYL_DEACT;
        }
    }

    pub(super) fn apply_equipment_delta(&mut self, delta: &EcoBusDelta, out: &mut EcoStepOutput) {
        if let Some(v) = delta.regen_type {
            if !self.live_ieloop_proven || v == 2 {
                self.eco.regen_type = v;
            }
            self.eco.valid_mask |= EEM_VALID_REGEN_EQUIP | EEM_VALID_EQUIP_FLAGS;
        }
        if let Some(v) = delta.bisg_type {
            self.eco.bisg_type = v;
            self.eco.valid_mask |= EEM_VALID_EQUIP_FLAGS;
        }
        if let Some(v) = delta.fuel_type_primary {
            self.eco.fuel_type = v;
            self.has_primary_fuel_type = true;
            self.eco.valid_mask |= EEM_VALID_FUEL_EQUIP | EEM_VALID_EQUIP_FLAGS;
        } else if let Some(v) = delta.fuel_type_fallback {
            if !self.has_primary_fuel_type {
                self.eco.fuel_type = v;
            }
            self.eco.valid_mask |= EEM_VALID_FUEL_EQUIP | EEM_VALID_EQUIP_FLAGS;
        }

        // Multi-evidence passive i-ELOOP auto-detect: `0x0123 BF10` broadcasts infrequently,
        // whereas `0x0153`, `0x0112`, `0x0147`, and `0x0149` arrive on every drive.
        let live_ieloop_hit = matches!(delta.regen_type, Some(2))
            || matches!(delta.dcdc_out_u_rq, Some(1..=254))
            || matches!(delta.cap_soc_pct_warn, Some(1..=100))
            || matches!(delta.cap_charge_bar_lvl, Some(1..=6))
            || matches!(delta.elec_load_iel_raw, Some(1..=0xfffe))
            || matches!(delta.regen_power_iel_raw, Some(1..=0xfffe));
        if live_ieloop_hit {
            self.live_ieloop_proven = true;
            self.eco.regen_type = 2;
            self.eco.valid_mask |= EEM_VALID_REGEN_EQUIP | EEM_VALID_EQUIP_FLAGS;
            if self.persisted_ieloop_equipped != Some(true) {
                self.persisted_ieloop_equipped = Some(true);
                out.persist_ieloop_equipped = Some(true);
            }
        } else if delta.regen_type == Some(0) && !self.live_ieloop_proven {
            // Explicit negative proof from `0x0123 BF10` (`regen_type == 0`) with no live i-ELOOP
            // telemetry observed this boot (if live i-ELOOP arrives later, live hardware wins).
            self.eco.regen_type = 0;
            self.eco.valid_mask |= EEM_VALID_REGEN_EQUIP | EEM_VALID_EQUIP_FLAGS;
            if self.persisted_ieloop_equipped != Some(false) {
                self.persisted_ieloop_equipped = Some(false);
                out.persist_ieloop_equipped = Some(false);
            }
        }
    }
}

#[inline]
fn set_flag_u8(byte: &mut u8, bit: u8, set: bool) {
    if set {
        *byte |= bit;
    } else {
        *byte &= !bit;
    }
}

#[inline]
fn set_flag_u16(word: &mut u16, bit: u16, set: bool) {
    if set {
        *word |= bit;
    } else {
        *word &= !bit;
    }
}
