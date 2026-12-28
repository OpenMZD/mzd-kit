// SPDX-License-Identifier: GPL-3.0-or-later
//! Mazda i-ELOOP / Fuel Economy / i-stop (`EvtEnergyEconomy`, `0x001E`) wire types and merge logic.

/// Presence bitmask bits for [`EnergyEconomyEvent`] (`MZD_EEM_VALID_*` in `sdk/include/mzd.h`).
pub const EEM_VALID_PULSES: u32 = 1 << 0;
pub const EEM_VALID_CLUSTER_AVG: u32 = 1 << 1;
pub const EEM_VALID_UNITS: u32 = 1 << 2;
pub const EEM_VALID_IELOOP_BARS: u32 = 1 << 3;
pub const EEM_VALID_IELOOP_TOTALS: u32 = 1 << 4;
pub const EEM_VALID_IELOOP_FLOW: u32 = 1 << 5;
pub const EEM_VALID_IELOOP_WARN: u32 = 1 << 6;
pub const EEM_VALID_ISTOP_STATE: u32 = 1 << 7;
pub const EEM_VALID_ISTOP_READINESS: u32 = 1 << 8;
pub const EEM_VALID_CYL_DEACT: u32 = 1 << 9;
pub const EEM_VALID_EQUIP_FLAGS: u32 = 1 << 10;
pub const EEM_VALID_OIL_DETERIOR: u32 = 1 << 11;
pub const EEM_VALID_DCDC: u32 = 1 << 12;
pub const EEM_VALID_REGEN_EQUIP: u32 = 1 << 13;
pub const EEM_VALID_FUEL_EQUIP: u32 = 1 << 14;

/// Bitmask flags for [`EnergyEconomyEvent::dcdc_flags`] (`MZD_DCDC_FLAG_*` in `sdk/include/mzd.h`,
/// decoded from Public CAN `0x0153` / `CAN 0x20A`).
pub const DCDC_FLAG_FORCED_TERM: u8 = 1 << 0;
pub const DCDC_FLAG_CTL_START: u8 = 1 << 1;
pub const DCDC_FLAG_DIR_CNNCT_RLY: u8 = 1 << 2;
pub const DCDC_FLAG_RSTRT_SWTCH: u8 = 1 << 3;
pub const DCDC_FLAG_CAPA_DCHRG: u8 = 1 << 4;

/// Bitmask flags for [`EnergyEconomyEvent::istop_flags`] (`MZD_ISTOP_FLAG_*` in `sdk/include/mzd.h`).
pub const ISTOP_FLAG_READY: u16 = 1 << 0;
pub const ISTOP_FLAG_PT_READY: u16 = 1 << 1;
pub const ISTOP_FLAG_DENY_BATT: u16 = 1 << 2;
pub const ISTOP_FLAG_DENY_AC: u16 = 1 << 3;
pub const ISTOP_FLAG_DENY_KEY_CABIN: u16 = 1 << 4;
pub const ISTOP_FLAG_DENY_STEER: u16 = 1 << 5;
pub const ISTOP_FLAG_DENY_BRAKE: u16 = 1 << 6;
pub const ISTOP_FLAG_DENY_DPF: u16 = 1 << 7;
pub const ISTOP_FLAG_DENY_NRANGE: u16 = 1 << 8;
pub const ISTOP_FLAG_LAMP_GREEN: u16 = 1 << 9;
pub const ISTOP_FLAG_LAMP_AMBER: u16 = 1 << 10;
pub const ISTOP_FLAG_HEC_AVG_RESET: u16 = 1 << 11;

/// Display fuel economy unit derived from cluster distance & fuel-unit configuration.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FuelEconomyUnit {
    MpgUs = 0,
    LPer100Km = 1,
    KmPerL = 2,
}

/// Normalized i-ELOOP, fuel economy, i-stop (SISS), and cylinder deactivation telemetry snapshot
/// (`EvtEnergyEconomy`, `0x001E`, fixed 48 B C-ABI `struct mzd_evt_energy_economy`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EnergyEconomyEvent {
    pub valid_mask: u32,
    pub odo_pulse_total: u32,
    pub fuel_pulse_total: u32,
    pub cluster_avg_fuel_raw: u16,
    pub svd_fuel_rate_raw: u16,
    pub svd_fuel_ieloop_raw: u16,
    pub regen_power_iel_raw: u16,
    pub elec_load_iel_raw: u16,
    pub istop_flags: u16,
    pub regen_bar_lvl: u8,
    pub cap_charge_bar_lvl: u8,
    pub cap_to_elec_active: u8,
    pub energy_flow_state: u8,
    pub cap_soc_level: u8,
    pub cap_soc_pct_warn: u8,
    pub siss_status: u8,
    pub siss_engine_state: u8,
    pub cyl_state: u8,
    pub dist_unit_cfg: u8,
    pub fuel_unit_cfg: u8,
    pub regen_type: u8,
    pub bisg_type: u8,
    pub fuel_type: u8,
    pub oil_deteriorate_lvl: u8,
    pub trip_reset_sync_mode: u8,
    /// `0x0153` (`CAN 0x20A`) DC-DC converter & bypass relay flags (`DCDC_FLAG_*`, valid when
    /// [`EEM_VALID_DCDC`] is set).
    pub dcdc_flags: u8,
    /// `0x0153` bit 4 `p[6]` `DcdcOut_U_Rq` (`100..=180` observed on live car; `0xFF` = SNA;
    /// `0` when [`EEM_VALID_DCDC`] is clear).
    pub dcdc_out_u_rq: u8,
    /// `0x0153` bit 10 `p[12]` `DcdcSocChrgOver_U_Rq` (`17` = 12 V battery recovery cap,
    /// `31` = full 25 V EDLC regen unlocked).
    pub dcdc_soc_chrg_over_u_rq: u8,
    /// `0x0112 (mask=0x02)` `p[1]` `RegenCtlStat_D_Actl` (`0` = off/unknown, `1` = standby,
    /// `2` = active deceleration regen; valid under [`EEM_VALID_IELOOP_WARN`]).
    pub regen_ctl_stat: u8,
}

impl EnergyEconomyEvent {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.valid_mask == 0
    }

    /// `true` once a real `0x0153` (`CAN 0x20A`) DC-DC converter status frame has been decoded.
    #[inline]
    pub const fn dcdc_valid(&self) -> bool {
        (self.valid_mask & EEM_VALID_DCDC) != 0
    }

    /// `0x0153` `DcdcCtlStrt_B_Rq`: `Some(false)` = DC-DC standby/off, `Some(true)` = active,
    /// `None` if `0x0153` has not been received.
    #[inline]
    pub const fn dcdc_ctl_start(&self) -> Option<bool> {
        if self.dcdc_valid() {
            Some((self.dcdc_flags & DCDC_FLAG_CTL_START) != 0)
        } else {
            None
        }
    }

    /// `0x0153` `DirCnnctRlyCtl_B_Rq`: `Some(true)` = Direct-Connect Bypass Relay closed
    /// (alternator direct to 12 V bus), `Some(false)` = open (EDLC/DC-DC active).
    #[inline]
    pub const fn dcdc_direct_connect_relay(&self) -> Option<bool> {
        if self.dcdc_valid() {
            Some((self.dcdc_flags & DCDC_FLAG_DIR_CNNCT_RLY) != 0)
        } else {
            None
        }
    }

    /// `0x0153` `DcdcForcedTermination_B_Rq`: `Some(true)` if forced termination is requested.
    #[inline]
    pub const fn dcdc_forced_termination(&self) -> Option<bool> {
        if self.dcdc_valid() {
            Some((self.dcdc_flags & DCDC_FLAG_FORCED_TERM) != 0)
        } else {
            None
        }
    }

    /// `true` when `0x0153` reports `DcdcSocChrgOver_U_Rq == 17` (12 V battery recovery cap mode,
    /// as opposed to `31` = full 25 V EDLC regen unlocked).
    #[inline]
    pub const fn dcdc_charging_12v_recovery(&self) -> bool {
        self.dcdc_valid() && self.dcdc_soc_chrg_over_u_rq == 17
    }

    /// Whether the vehicle is equipped with Mazda i-ELOOP (`REGEN_Types == 2`, matching Stock
    /// factory OEM energy-economy equipment semantics), strictly gated on [`EEM_VALID_REGEN_EQUIP`].
    #[inline]
    pub const fn ieloop_equipped(&self) -> Option<bool> {
        if (self.valid_mask & EEM_VALID_REGEN_EQUIP) != 0 {
            Some(self.regen_type == 2)
        } else {
            None
        }
    }

    /// Whether the vehicle is equipped with Mazda i-stop (`FuelType ∈ {10, 11}`, matching Stock
    /// factory OEM energy-economy equipment semantics), strictly gated on
    /// [`EEM_VALID_FUEL_EQUIP`] so all-zero `0x0108`/`0x0159` frames on non-i-stop trims never
    /// produce false positives.
    #[inline]
    pub const fn istop_equipped(&self) -> Option<bool> {
        if (self.valid_mask & EEM_VALID_FUEL_EQUIP) != 0 {
            Some(self.fuel_type == 10 || self.fuel_type == 11)
        } else {
            None
        }
    }

    /// Resolve the active display [`FuelEconomyUnit`] from cluster unit configuration.
    ///
    /// Imperial distance (`dist_unit_cfg == 2` or `imperial_distance_override == Some(true)`)
    /// selects [`FuelEconomyUnit::MpgUs`]; metric distance selects [`FuelEconomyUnit::KmPerL`]
    /// when `fuel_unit_cfg == 2` under [`EEM_VALID_UNITS`], otherwise [`FuelEconomyUnit::LPer100Km`].
    #[inline]
    pub const fn fuel_unit(&self, imperial_distance_override: Option<bool>) -> FuelEconomyUnit {
        let imperial = match imperial_distance_override {
            Some(v) => v,
            None => (self.valid_mask & EEM_VALID_UNITS) != 0 && self.dist_unit_cfg == 2,
        };
        if imperial {
            FuelEconomyUnit::MpgUs
        } else if (self.valid_mask & EEM_VALID_UNITS) != 0 && self.fuel_unit_cfg == 2 {
            FuelEconomyUnit::KmPerL
        } else {
            FuelEconomyUnit::LPer100Km
        }
    }

    /// Validated cluster cumulative average fuel consumption in `0.01 L/100km` units (`0..=16_100`).
    ///
    /// Returns `None` if [`EEM_VALID_CLUSTER_AVG`] is clear or the raw value is over-range
    /// (`0xFFFD`) / SNA (`0xFFFF`).
    #[inline]
    pub const fn cluster_avg_fuel_l_per_100km_x100(&self) -> Option<u16> {
        if (self.valid_mask & EEM_VALID_CLUSTER_AVG) != 0 && self.cluster_avg_fuel_raw <= 16_100 {
            Some(self.cluster_avg_fuel_raw)
        } else {
            None
        }
    }

    /// Validated cluster cumulative average fuel economy in **`0.1 US MPG`** (tenths of US MPG).
    ///
    /// Applies Mazda Gen-1's exact integer rounding formula with div-by-zero protection and a
    /// `99.9 US MPG` (`999`) clamp whenever `cluster_avg_fuel_raw <= 235` (`<= 2.35 L/100km`).
    #[inline]
    pub const fn cluster_avg_fuel_us_mpg_x10(&self) -> Option<u16> {
        match self.cluster_avg_fuel_l_per_100km_x100() {
            Some(x) if x <= 235 => Some(999),
            Some(x) => Some(((2_351_808u32 / (x as u32) + 5) / 10) as u16),
            None => None,
        }
    }

    /// Validated cluster cumulative average fuel economy in **`0.1 km/L`** (tenths of km/L).
    ///
    /// Applies Mazda Gen-1's exact integer rounding formula (`(1_000_000 / x + 5) / 10`) with
    /// div-by-zero protection and Mazda's factory `60.0 km/L` (`600`) ceiling whenever
    /// `cluster_avg_fuel_raw <= 166` (`<= 1.66 L/100km`).
    #[inline]
    pub const fn cluster_avg_fuel_km_per_l_x10(&self) -> Option<u16> {
        match self.cluster_avg_fuel_l_per_100km_x100() {
            Some(x) if x <= 166 => Some(600),
            Some(x) => Some(((1_000_000u32 / (x as u32) + 5) / 10) as u16),
            None => None,
        }
    }

    /// Merge all fields covered by `delta.valid_mask` into `self` without wiping unrelated
    /// already-populated fields.
    pub fn merge_from(&mut self, delta: &Self) {
        let m = delta.valid_mask;
        if m == 0 {
            return;
        }
        if (m & EEM_VALID_PULSES) != 0 {
            self.odo_pulse_total = delta.odo_pulse_total;
            self.fuel_pulse_total = delta.fuel_pulse_total;
        }
        if (m & EEM_VALID_CLUSTER_AVG) != 0 {
            self.cluster_avg_fuel_raw = delta.cluster_avg_fuel_raw;
            if (delta.istop_flags & ISTOP_FLAG_HEC_AVG_RESET) != 0 {
                self.istop_flags |= ISTOP_FLAG_HEC_AVG_RESET;
            } else {
                self.istop_flags &= !ISTOP_FLAG_HEC_AVG_RESET;
            }
        }
        if (m & EEM_VALID_UNITS) != 0 {
            if delta.dist_unit_cfg != 0 || (self.valid_mask & EEM_VALID_UNITS) == 0 {
                self.dist_unit_cfg = delta.dist_unit_cfg;
            }
            if delta.fuel_unit_cfg != 0 || (self.valid_mask & EEM_VALID_UNITS) == 0 {
                self.fuel_unit_cfg = delta.fuel_unit_cfg;
            }
        }
        self.merge_ieloop_from(delta, m);
        self.merge_istop_and_equip_from(delta, m);
        self.merge_dcdc_from(delta, m);
        if delta.trip_reset_sync_mode != 0 {
            self.trip_reset_sync_mode = delta.trip_reset_sync_mode;
        }
        self.valid_mask |= m;
    }

    fn merge_ieloop_from(&mut self, delta: &Self, m: u32) {
        if (m & EEM_VALID_IELOOP_BARS) != 0 {
            let had = (self.valid_mask & EEM_VALID_IELOOP_BARS) != 0;
            if delta.regen_bar_lvl != 0xFF {
                self.regen_bar_lvl = delta.regen_bar_lvl;
            } else if !had {
                self.regen_bar_lvl = 0;
            }
            if delta.cap_charge_bar_lvl != 0xFF {
                self.cap_charge_bar_lvl = delta.cap_charge_bar_lvl;
            } else if !had {
                self.cap_charge_bar_lvl = 0;
            }
            if delta.cap_to_elec_active != 0xFF {
                self.cap_to_elec_active = delta.cap_to_elec_active;
            } else if !had {
                self.cap_to_elec_active = 0;
            }
        }
        if (m & EEM_VALID_IELOOP_TOTALS) != 0 {
            let had = (self.valid_mask & EEM_VALID_IELOOP_TOTALS) != 0;
            if delta.svd_fuel_rate_raw != 0xFFFF || !had {
                self.svd_fuel_rate_raw = delta.svd_fuel_rate_raw;
            }
            if delta.svd_fuel_ieloop_raw != 0xFFFF || !had {
                self.svd_fuel_ieloop_raw = delta.svd_fuel_ieloop_raw;
            }
            if delta.regen_power_iel_raw != 0xFFFF || !had {
                self.regen_power_iel_raw = delta.regen_power_iel_raw;
            }
            if delta.elec_load_iel_raw != 0xFFFF || !had {
                self.elec_load_iel_raw = delta.elec_load_iel_raw;
            }
        }
        if (m & EEM_VALID_IELOOP_FLOW) != 0 {
            let had = (self.valid_mask & EEM_VALID_IELOOP_FLOW) != 0;
            if delta.energy_flow_state != 0xFF {
                self.energy_flow_state = delta.energy_flow_state;
            } else if !had {
                self.energy_flow_state = 0;
            }
            if delta.cap_soc_level != 8 && delta.cap_soc_level != 0xFF {
                self.cap_soc_level = delta.cap_soc_level;
            } else if !had {
                self.cap_soc_level = if delta.cap_soc_level == 0xFF {
                    0
                } else {
                    delta.cap_soc_level
                };
            }
        }
        if (m & EEM_VALID_IELOOP_WARN) != 0 {
            let had = (self.valid_mask & EEM_VALID_IELOOP_WARN) != 0;
            if delta.cap_soc_pct_warn <= 100 || !had {
                self.cap_soc_pct_warn = delta.cap_soc_pct_warn;
            }
            if delta.regen_ctl_stat != 0xFF {
                self.regen_ctl_stat = delta.regen_ctl_stat;
            } else if !had {
                self.regen_ctl_stat = 0;
            }
        }
    }

    fn merge_istop_and_equip_from(&mut self, delta: &Self, m: u32) {
        if (m & EEM_VALID_ISTOP_STATE) != 0 {
            self.siss_status = delta.siss_status;
            self.siss_engine_state = delta.siss_engine_state;
            let lamp_mask = ISTOP_FLAG_LAMP_GREEN | ISTOP_FLAG_LAMP_AMBER;
            self.istop_flags = (self.istop_flags & !lamp_mask) | (delta.istop_flags & lamp_mask);
        }
        if (m & EEM_VALID_ISTOP_READINESS) != 0 {
            let rdy_mask = ISTOP_FLAG_READY
                | ISTOP_FLAG_PT_READY
                | ISTOP_FLAG_DENY_BATT
                | ISTOP_FLAG_DENY_AC
                | ISTOP_FLAG_DENY_KEY_CABIN
                | ISTOP_FLAG_DENY_STEER
                | ISTOP_FLAG_DENY_BRAKE
                | ISTOP_FLAG_DENY_DPF
                | ISTOP_FLAG_DENY_NRANGE;
            self.istop_flags = (self.istop_flags & !rdy_mask) | (delta.istop_flags & rdy_mask);
        }
        if (m & EEM_VALID_CYL_DEACT) != 0 {
            self.cyl_state = delta.cyl_state;
        }
        if (m & EEM_VALID_REGEN_EQUIP) != 0 {
            self.regen_type = delta.regen_type;
            self.valid_mask |= EEM_VALID_EQUIP_FLAGS;
        }
        if (m & EEM_VALID_FUEL_EQUIP) != 0 {
            self.fuel_type = delta.fuel_type;
            self.valid_mask |= EEM_VALID_EQUIP_FLAGS;
        }
        if (m & EEM_VALID_EQUIP_FLAGS) != 0 && delta.bisg_type != 0 {
            self.bisg_type = delta.bisg_type;
        }
        if (m & EEM_VALID_OIL_DETERIOR) != 0 {
            self.oil_deteriorate_lvl = delta.oil_deteriorate_lvl;
        }
    }

    fn merge_dcdc_from(&mut self, delta: &Self, m: u32) {
        if (m & EEM_VALID_DCDC) != 0 {
            let had = (self.valid_mask & EEM_VALID_DCDC) != 0;
            if delta.dcdc_flags != 0xFF {
                self.dcdc_flags = delta.dcdc_flags;
            } else if !had {
                self.dcdc_flags = 0;
            }
            if delta.dcdc_out_u_rq != 0 || !had {
                self.dcdc_out_u_rq = delta.dcdc_out_u_rq;
            }
            if delta.dcdc_soc_chrg_over_u_rq != 0 || !had {
                self.dcdc_soc_chrg_over_u_rq = delta.dcdc_soc_chrg_over_u_rq;
            }
        }
    }

    /// Capacitor charge bar count (`0..=6`), preferring authoritative `0x0147` (`EEM_VALID_IELOOP_BARS`,
    /// `cap_charge_bar_lvl <= 6`) and falling back to `0x0179` (`EEM_VALID_IELOOP_FLOW`,
    /// `cap_soc_level in 1..=6`, rejecting `0` not-applicable, `7` reserved, and `8` keep-prior).
    #[inline]
    pub const fn cap_charge_bars(&self) -> Option<u8> {
        if (self.valid_mask & EEM_VALID_IELOOP_BARS) != 0 && self.cap_charge_bar_lvl <= 6 {
            Some(self.cap_charge_bar_lvl)
        } else if (self.valid_mask & EEM_VALID_IELOOP_FLOW) != 0
            && self.cap_soc_level >= 1
            && self.cap_soc_level <= 6
        {
            Some(self.cap_soc_level)
        } else {
            None
        }
    }

    /// Validated raw capacitor state-of-charge percentage (`0..=100%`) from `0x0112`, rejecting
    /// `0xFF` SNA values.
    #[inline]
    pub const fn cap_soc_pct(&self) -> Option<u8> {
        if (self.valid_mask & EEM_VALID_IELOOP_WARN) != 0 && self.cap_soc_pct_warn <= 100 {
            Some(self.cap_soc_pct_warn)
        } else {
            None
        }
    }

    /// Live i-ELOOP regenerative generation power in Watts (`1 W/LSB`), rejecting `0xFFFF` SNA.
    #[inline]
    pub const fn regen_watts(&self) -> Option<u16> {
        if (self.valid_mask & EEM_VALID_IELOOP_TOTALS) != 0 && self.regen_power_iel_raw != 0xFFFF {
            Some(self.regen_power_iel_raw)
        } else {
            None
        }
    }

    /// Live i-ELOOP electrical load power in Watts (`1 W/LSB`), rejecting `0xFFFF` SNA.
    #[inline]
    pub const fn elec_load_watts(&self) -> Option<u16> {
        if (self.valid_mask & EEM_VALID_IELOOP_TOTALS) != 0 && self.elec_load_iel_raw != 0xFFFF {
            Some(self.elec_load_iel_raw)
        } else {
            None
        }
    }

    /// Whether deceleration regeneration is currently active.
    ///
    /// Live `0x0149` Watts (`EEM_VALID_IELOOP_TOTALS`, `!= 0xFFFF`) takes strict precedence over
    /// `0x0147` regen bars (preventing stale latched bar levels from faking active regen after
    /// generation drops to `0 W`). When `0x0149` is absent or `0xFFFF` SNA, falls back to
    /// `0x0147` (`regen_bar_lvl in 1..=10`) or `0x0112` (`regen_ctl_stat == 2`).
    #[inline]
    pub const fn is_regen_active(&self) -> bool {
        if (self.valid_mask & EEM_VALID_IELOOP_TOTALS) != 0 && self.regen_power_iel_raw != 0xFFFF {
            self.regen_power_iel_raw > 0
        } else {
            let has_bars = (self.valid_mask & EEM_VALID_IELOOP_BARS) != 0
                && self.regen_bar_lvl >= 1
                && self.regen_bar_lvl <= 10;
            let has_ctl =
                (self.valid_mask & EEM_VALID_IELOOP_WARN) != 0 && self.regen_ctl_stat == 2;
            has_bars || has_ctl
        }
    }
}
