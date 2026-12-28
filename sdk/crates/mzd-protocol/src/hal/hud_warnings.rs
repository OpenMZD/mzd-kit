// SPDX-License-Identifier: GPL-3.0-or-later
//! Active Driving Display HUD status (`0x0020`) and vehicle warnings (`0x0022`) wire event types.

use super::hello::HudGuidanceSource;

/// Presence bitmask bits for [`HudStatusEvent::valid_mask`] (`MZD_HUD_VALID_*` in `sdk/include/mzd.h`).
pub const HUD_VALID_EQUIPPED: u32 = 1 << 0;
pub const HUD_VALID_ACTIVE: u32 = 1 << 1;
pub const HUD_VALID_TYPE: u32 = 1 << 2;
pub const HUD_VALID_TSR: u32 = 1 << 3;
pub const HUD_VALID_OWNER: u32 = 1 << 4;

const HUD_VALID_KNOWN: u32 =
    HUD_VALID_EQUIPPED | HUD_VALID_ACTIVE | HUD_VALID_TYPE | HUD_VALID_TSR | HUD_VALID_OWNER;

/// Normalized Active Driving Display (HUD) hardware type values for [`HudStatusEvent::hud_type`]
/// (`MZD_HUD_TYPE_*` in `sdk/include/mzd.h`).
pub const HUD_TYPE_NONE: u8 = 0;
pub const HUD_TYPE_MONO_COMBINER: u8 = 1;
pub const HUD_TYPE_COLOR_COMBINER: u8 = 2;
pub const HUD_TYPE_J78_WINDSHIELD: u8 = 3;

/// Sentinel value for [`HudStatusEvent::owner`] when no guidance source holds HUD ownership.
pub const HUD_OWNER_NONE: u8 = 0xFF;

/// Normalized Active Driving Display (ADD HUD) equipment, hardware type, Traffic Sign Recognition
/// (TSR), and Layer-1 guidance owner snapshot (`EvtHudStatus`, `0x0020`, fixed 12 B C-ABI
/// `struct mzd_evt_hud_status`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
///
/// - `HUD_VALID_EQUIPPED`: `0x0124 p[9]` (`HUD_Equip_B_Status`, `0`/`1`).
/// - `HUD_VALID_ACTIVE`: `0x0134 p[10]` (`HUD_ACTIVE_B`, `0`/`1`).
/// - `HUD_VALID_TYPE`: mapped cleanly from `0x0134 p[11]` (`MULTIDISPLD_HUD_TYPE`: `0` ->
///   [`HUD_TYPE_MONO_COMBINER`], `1` -> [`HUD_TYPE_COLOR_COMBINER`], `2` ->
///   [`HUD_TYPE_J78_WINDSHIELD`]) or [`HUD_TYPE_NONE`] when unequipped.
/// - `HUD_VALID_TSR`: `0x014F p[1]` (`TSR_Feature_Mode`) & `p[2]` (`TSR_Feature_Status`).
/// - `HUD_VALID_OWNER`: current Layer-1 guidance owner ([`HudGuidanceSource`] `0..=2` or
///   [`HUD_OWNER_NONE`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HudStatusEvent {
    pub valid_mask: u32,
    pub equipped: u8,
    pub active: u8,
    pub hud_type: u8,
    pub owner: u8,
    pub tsr_status: u8,
    pub tsr_mode: u8,
}

impl Default for HudStatusEvent {
    fn default() -> Self {
        Self {
            valid_mask: 0,
            equipped: 0,
            active: 0,
            hud_type: HUD_TYPE_NONE,
            owner: HUD_OWNER_NONE,
            tsr_status: 0,
            tsr_mode: 0,
        }
    }
}

impl HudStatusEvent {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        (self.valid_mask & HUD_VALID_KNOWN) == 0
    }

    #[inline]
    pub const fn has_valid(&self, bit: u32) -> bool {
        (self.valid_mask & bit) != 0
    }

    /// Map a raw `0x0134 p[11]` `MULTIDISPLD_HUD_TYPE` wire byte (`0..=2`) to [`HUD_TYPE_MONO_COMBINER`]..=[`HUD_TYPE_J78_WINDSHIELD`], failing closed on SNA or unknown values.
    #[inline]
    pub const fn map_wire_hud_type(raw: u8) -> Option<u8> {
        match raw {
            0 => Some(HUD_TYPE_MONO_COMBINER),
            1 => Some(HUD_TYPE_COLOR_COMBINER),
            2 => Some(HUD_TYPE_J78_WINDSHIELD),
            _ => None,
        }
    }

    #[inline]
    pub const fn is_equipped(&self) -> Option<bool> {
        if self.has_valid(HUD_VALID_EQUIPPED) {
            Some(self.equipped != 0)
        } else {
            None
        }
    }

    #[inline]
    pub const fn is_active(&self) -> Option<bool> {
        if self.has_valid(HUD_VALID_ACTIVE) {
            Some(self.active != 0)
        } else {
            None
        }
    }

    /// Validated normalized HUD hardware type (`HUD_TYPE_NONE..=HUD_TYPE_J78_WINDSHIELD`).
    #[inline]
    pub const fn hud_type(&self) -> Option<u8> {
        if self.has_valid(HUD_VALID_TYPE) && self.hud_type <= HUD_TYPE_J78_WINDSHIELD {
            Some(self.hud_type)
        } else {
            None
        }
    }

    /// Current Layer-1 arbitrated guidance owner (`None` when unowned or unobserved).
    #[inline]
    pub fn guidance_owner(&self) -> Option<HudGuidanceSource> {
        if self.has_valid(HUD_VALID_OWNER) {
            HudGuidanceSource::try_from(self.owner).ok()
        } else {
            None
        }
    }

    /// Validated Traffic Sign Recognition `(tsr_mode, tsr_status)` pair from `0x014F`, rejecting `0xFF` SNA.
    #[inline]
    pub const fn tsr(&self) -> Option<(u8, u8)> {
        if self.has_valid(HUD_VALID_TSR) && self.tsr_mode != 0xFF && self.tsr_status != 0xFF {
            Some((self.tsr_mode, self.tsr_status))
        } else {
            None
        }
    }

    /// Merge all fields covered by `delta.valid_mask` into `self` without clobbering unrelated
    /// fields, rejecting unknown upper mask bits and out-of-range/SNA field values fail-closed.
    pub fn merge_from(&mut self, delta: &Self) {
        let m = delta.valid_mask & HUD_VALID_KNOWN;
        if m == 0 {
            return;
        }
        let mut accepted = 0u32;
        if (m & HUD_VALID_EQUIPPED) != 0 {
            self.equipped = u8::from(delta.equipped != 0);
            accepted |= HUD_VALID_EQUIPPED;
        }
        if (m & HUD_VALID_ACTIVE) != 0 {
            self.active = u8::from(delta.active != 0);
            accepted |= HUD_VALID_ACTIVE;
        }
        if (m & HUD_VALID_TYPE) != 0 && delta.hud_type <= HUD_TYPE_J78_WINDSHIELD {
            self.hud_type = delta.hud_type;
            accepted |= HUD_VALID_TYPE;
        }
        if (m & HUD_VALID_TSR) != 0 && delta.tsr_mode != 0xFF && delta.tsr_status != 0xFF {
            self.tsr_mode = delta.tsr_mode;
            self.tsr_status = delta.tsr_status;
            accepted |= HUD_VALID_TSR;
        }
        if (m & HUD_VALID_OWNER) != 0
            && (delta.owner == HUD_OWNER_NONE || HudGuidanceSource::try_from(delta.owner).is_ok())
        {
            self.owner = delta.owner;
            accepted |= HUD_VALID_OWNER;
        }
        self.valid_mask |= accepted;
    }
}

/// Source frame freshness bits for [`VehicleWarningsEvent::valid_mask`] (`MZD_WARN_SRC_*`).
pub const WARN_SRC_0157: u32 = 1 << 0;
pub const WARN_SRC_0106: u32 = 1 << 1;
pub const WARN_SRC_0143: u32 = 1 << 2;
pub const WARN_SRC_0102: u32 = 1 << 3;
pub const WARN_SRC_0158: u32 = 1 << 4;

const WARN_SRC_KNOWN: u32 =
    WARN_SRC_0157 | WARN_SRC_0106 | WARN_SRC_0143 | WARN_SRC_0102 | WARN_SRC_0158;

/// Verified read-only telltale bits for [`VehicleWarningsEvent::warning_bits_lo`] (`MZD_WARN_*`).
pub const WARN_MIL: u64 = 1 << 0;
pub const WARN_GLOWPLUG: u64 = 1 << 1;
pub const WARN_BATTERY_CHARGING: u64 = 1 << 2;
pub const WARN_FUEL_CAP_OFF: u64 = 1 << 3;
pub const WARN_OIL_PRESSURE: u64 = 1 << 4;
pub const WARN_FUEL_FILTER: u64 = 1 << 5;
pub const WARN_OIL_DETERIORATE: u64 = 1 << 6;
pub const WARN_DPF: u64 = 1 << 7;
pub const WARN_SEDIMENT: u64 = 1 << 8;
pub const WARN_OIL_LEVEL: u64 = 1 << 9;
pub const WARN_ETC: u64 = 1 << 10;
pub const WARN_AFTER_RUN_COOL: u64 = 1 << 11;
pub const WARN_GLOBAL_CONFIG: u64 = 1 << 12;
pub const WARN_OIL_PSOL: u64 = 1 << 13;
pub const WARN_BRAKE_SW_FAIL: u64 = 1 << 14;
pub const WARN_BMS: u64 = 1 << 15;
pub const WARN_REGEN_BRK_FAIL: u64 = 1 << 16;
pub const WARN_COOLANT_TEMP_HIGH: u64 = 1 << 17;
pub const WARN_FREEZE_ICE: u64 = 1 << 18;
pub const WARN_LOW_FUEL: u64 = 1 << 19;
pub const WARN_TPMS: u64 = 1 << 20;
pub const WARN_AWD_4X4: u64 = 1 << 21;
pub const WARN_EPB_RED: u64 = 1 << 22;
pub const WARN_EPB_MALFUNCTION: u64 = 1 << 23;
pub const WARN_ACTIVE_BONNET: u64 = 1 << 24;
pub const WARN_EVP_MALFUNCTION: u64 = 1 << 25;
pub const WARN_RUNFLAT: u64 = 1 << 26;
pub const WARN_OIL_LEVEL_PT: u64 = 1 << 27;
pub const WARN_OVER_REV: u64 = 1 << 28;

/// Pairwise-disjoint warning bit masks owned by each VIP source frame (`WARN_SRC_*`).
pub const WARN_BITS_MASK_0157: u64 = WARN_MIL
    | WARN_GLOWPLUG
    | WARN_BATTERY_CHARGING
    | WARN_FUEL_CAP_OFF
    | WARN_OIL_PRESSURE
    | WARN_FUEL_FILTER
    | WARN_OIL_DETERIORATE
    | WARN_DPF
    | WARN_SEDIMENT
    | WARN_OIL_LEVEL
    | WARN_ETC
    | WARN_AFTER_RUN_COOL;
pub const WARN_BITS_MASK_0106: u64 =
    WARN_GLOBAL_CONFIG | WARN_OIL_PSOL | WARN_BRAKE_SW_FAIL | WARN_BMS | WARN_REGEN_BRK_FAIL;
pub const WARN_BITS_MASK_0143: u64 =
    WARN_COOLANT_TEMP_HIGH | WARN_FREEZE_ICE | WARN_LOW_FUEL | WARN_TPMS | WARN_AWD_4X4;
pub const WARN_BITS_MASK_0102: u64 =
    WARN_EPB_RED | WARN_EPB_MALFUNCTION | WARN_ACTIVE_BONNET | WARN_EVP_MALFUNCTION | WARN_RUNFLAT;
pub const WARN_BITS_MASK_0158: u64 = WARN_OIL_LEVEL_PT | WARN_OVER_REV;

const _: () = {
    assert!((WARN_BITS_MASK_0157 & WARN_BITS_MASK_0106) == 0);
    assert!((WARN_BITS_MASK_0157 & WARN_BITS_MASK_0143) == 0);
    assert!((WARN_BITS_MASK_0157 & WARN_BITS_MASK_0102) == 0);
    assert!((WARN_BITS_MASK_0157 & WARN_BITS_MASK_0158) == 0);
    assert!((WARN_BITS_MASK_0106 & WARN_BITS_MASK_0143) == 0);
    assert!((WARN_BITS_MASK_0106 & WARN_BITS_MASK_0102) == 0);
    assert!((WARN_BITS_MASK_0106 & WARN_BITS_MASK_0158) == 0);
    assert!((WARN_BITS_MASK_0143 & WARN_BITS_MASK_0102) == 0);
    assert!((WARN_BITS_MASK_0143 & WARN_BITS_MASK_0158) == 0);
    assert!((WARN_BITS_MASK_0102 & WARN_BITS_MASK_0158) == 0);
    assert!(
        (WARN_BITS_MASK_0157
            | WARN_BITS_MASK_0106
            | WARN_BITS_MASK_0143
            | WARN_BITS_MASK_0102
            | WARN_BITS_MASK_0158)
            == ((1u64 << 29) - 1)
    );
};

/// Normalized read-only vehicle telltale and warning aggregation snapshot
/// (`EvtVehicleWarnings`, `0x0022`, fixed 24 B C-ABI `struct mzd_evt_vehicle_warnings`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
///
/// Aggregates five live vehicle VIP RX sources (`0x0157`, `0x0106`, `0x0143`, `0x0102`, `0x0158`),
/// each owning a strictly disjoint bitmask in [`Self::warning_bits_lo`] tracked by
/// [`Self::valid_mask`] (`WARN_SRC_*`). Updating one source cleanly sets or clears its owned
/// warnings without clobbering sibling sources.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VehicleWarningsEvent {
    pub warning_bits_lo: u64,
    pub valid_mask: u32,
    pub tpms_state_raw: u8,
    pub coolant_warn_raw: u8,
    pub epb_disp_raw: u8,
}

impl VehicleWarningsEvent {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        (self.valid_mask & WARN_SRC_KNOWN) == 0
    }

    #[inline]
    pub const fn has_source(&self, src_bit: u32) -> bool {
        (self.valid_mask & src_bit) != 0
    }

    /// Mask of currently active warning bits gated strictly to observed sources in `valid_mask`.
    #[inline]
    pub const fn active_warning_bits(&self) -> u64 {
        let mut allowed = 0u64;
        if (self.valid_mask & WARN_SRC_0157) != 0 {
            allowed |= WARN_BITS_MASK_0157;
        }
        if (self.valid_mask & WARN_SRC_0106) != 0 {
            allowed |= WARN_BITS_MASK_0106;
        }
        if (self.valid_mask & WARN_SRC_0143) != 0 {
            allowed |= WARN_BITS_MASK_0143;
        }
        if (self.valid_mask & WARN_SRC_0102) != 0 {
            allowed |= WARN_BITS_MASK_0102;
        }
        if (self.valid_mask & WARN_SRC_0158) != 0 {
            allowed |= WARN_BITS_MASK_0158;
        }
        self.warning_bits_lo & allowed
    }

    /// True when every bit in `warn_bits` (non-zero) is active and its owning VIP source is valid.
    #[inline]
    pub const fn has_warning(&self, warn_bits: u64) -> bool {
        warn_bits != 0 && (self.active_warning_bits() & warn_bits) == warn_bits
    }

    /// True when at least one validated warning telltale is currently active.
    #[inline]
    pub const fn any_warning_active(&self) -> bool {
        self.active_warning_bits() != 0
    }

    /// Count of currently active validated warning telltales.
    #[inline]
    pub const fn active_warning_count(&self) -> u32 {
        self.active_warning_bits().count_ones()
    }

    /// True when `0x0143 p[4]` (`EngCInt_Wrn_D_Rq`) reports the blue cold-coolant indicator (`3`).
    #[inline]
    pub const fn is_coolant_cold(&self) -> bool {
        self.has_source(WARN_SRC_0143) && self.coolant_warn_raw == 3
    }

    /// True when `0x0143 p[4]` reports red solid (`1`) or red flashing (`2`) coolant overheat.
    #[inline]
    pub const fn is_coolant_overheat(&self) -> bool {
        self.has_warning(WARN_COOLANT_TEMP_HIGH)
    }

    /// Merge all source groups covered by `delta.valid_mask` into `self` without clobbering
    /// unrelated source groups, while cleanly clearing warnings that transitioned off inside an
    /// updated source group.
    pub fn merge_from(&mut self, delta: &Self) {
        let m = delta.valid_mask & WARN_SRC_KNOWN;
        if m == 0 {
            return;
        }
        if (m & WARN_SRC_0157) != 0 {
            self.warning_bits_lo = (self.warning_bits_lo & !WARN_BITS_MASK_0157)
                | (delta.warning_bits_lo & WARN_BITS_MASK_0157);
        }
        if (m & WARN_SRC_0106) != 0 {
            self.warning_bits_lo = (self.warning_bits_lo & !WARN_BITS_MASK_0106)
                | (delta.warning_bits_lo & WARN_BITS_MASK_0106);
        }
        if (m & WARN_SRC_0143) != 0 {
            self.warning_bits_lo = (self.warning_bits_lo & !WARN_BITS_MASK_0143)
                | (delta.warning_bits_lo & WARN_BITS_MASK_0143);
            self.tpms_state_raw = delta.tpms_state_raw;
            self.coolant_warn_raw = delta.coolant_warn_raw;
        }
        if (m & WARN_SRC_0102) != 0 {
            self.warning_bits_lo = (self.warning_bits_lo & !WARN_BITS_MASK_0102)
                | (delta.warning_bits_lo & WARN_BITS_MASK_0102);
            self.epb_disp_raw = delta.epb_disp_raw;
        }
        if (m & WARN_SRC_0158) != 0 {
            self.warning_bits_lo = (self.warning_bits_lo & !WARN_BITS_MASK_0158)
                | (delta.warning_bits_lo & WARN_BITS_MASK_0158);
        }
        self.valid_mask |= m;
    }
}
