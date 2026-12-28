// SPDX-License-Identifier: GPL-3.0-or-later
//! Restraint/BSM/TPMS/ADAS (`0x001B`) and vehicle capabilities (`0x0018`) wire event types.

/// Presence bitmask bits for [`SafetyAdasEvent`] (`MZD_SAFETY_VALID_*` in `sdk/include/mzd.h`).
pub const SAFETY_VALID_RCM: u32 = 1 << 0;
pub const SAFETY_VALID_BSM: u32 = 1 << 1;
pub const SAFETY_VALID_TPMS: u32 = 1 << 2;
pub const SAFETY_VALID_DSC: u32 = 1 << 3;
pub const SAFETY_VALID_SCBS: u32 = 1 << 4;
pub const SAFETY_VALID_SMARTBRAKE: u32 = 1 << 5;
pub const SAFETY_VALID_CCM: u32 = 1 << 6;

/// Occupant/restraint flag bits for [`SafetyAdasEvent::occupant_flags`] (`MZD_OCCUPANT_*`).
///
/// `OCCUPANT_BUCKLE_DRIVER` and `OCCUPANT_BUCKLE_PASSENGER` follow `0x010D p[9..=10]` (`0` =
/// unbuckled, `1` = buckled, matching Mazda's 1-bit D-Bus boolean `FirstRowBuckleDriver` /
/// `FirstRowBucklePsngr`). `OCCUPANT_CRASH_FUEL_CUTOFF` is set strictly when `0x010D p[1] == 0x0A`.
pub const OCCUPANT_BUCKLE_DRIVER: u8 = 1 << 0;
pub const OCCUPANT_BUCKLE_PASSENGER: u8 = 1 << 1;
pub const OCCUPANT_AIRBAG_WARN: u8 = 1 << 2;
pub const OCCUPANT_CRASH_FUEL_CUTOFF: u8 = 1 << 3;
pub const OCCUPANT_DEPLOY_FRONT: u8 = 1 << 4;
pub const OCCUPANT_DEPLOY_REAR: u8 = 1 << 5;

/// BSM / RCTA flag bits for [`SafetyAdasEvent::bsm_rcta_flags`] (`MZD_BSM_RCTA_*`).
pub const BSM_RCTA_BSM_BUZZER: u8 = 1 << 0;
pub const BSM_RCTA_BSM_OFF: u8 = 1 << 1;
pub const BSM_RCTA_LEFT: u8 = 1 << 2;
pub const BSM_RCTA_RIGHT: u8 = 1 << 3;
pub const BSM_RCTA_BUZZER: u8 = 1 << 4;
pub const BSM_RCTA_OFF: u8 = 1 << 5;

/// ABS / DSC / TCS intervention bits for [`SafetyAdasEvent::dsc_active_flags`] (`MZD_DSC_ACTIVE_*`).
pub const DSC_ACTIVE_ABS: u8 = 1 << 0;
pub const DSC_ACTIVE_BRAKE_ASSIST: u8 = 1 << 1;
pub const DSC_ACTIVE_DSC: u8 = 1 << 2;
pub const DSC_ACTIVE_TCS: u8 = 1 << 3;
pub const DSC_ACTIVE_BRAKE_LAMP_REQ: u8 = 1 << 4;

/// ADAS fault/blockage bits for [`SafetyAdasEvent::adas_fault_flags`] (`MZD_ADAS_FAULT_*`).
pub const ADAS_FAULT_SCBS_UNAVAIL: u8 = 1 << 0;
pub const ADAS_FAULT_SCBS_BLOCKED: u8 = 1 << 1;
pub const ADAS_FAULT_CAM_OVERTEMP: u8 = 1 << 2;
pub const ADAS_FAULT_RADAR_BLOCKED: u8 = 1 << 3;
pub const ADAS_FAULT_DRSS_FAIL: u8 = 1 << 4;
pub const ADAS_FAULT_ACC_FAIL: u8 = 1 << 5;
pub const ADAS_FAULT_PCS_FAIL: u8 = 1 << 6;

/// Normalized restraint, BSM/RCTA, indirect ABS TPMS, DSC/ABS, and ADAS status snapshot
/// (`EvtSafetyAndAdas`, `0x001B`, fixed 32 B C-ABI `struct mzd_evt_safety_adas`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
///
/// Gen-1 Mazda3 uses indirect ABS wheel-speed TPMS (`0x0120`): only warning lamp, display, and
/// buzzer states exist (no per-wheel PSI sensors).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SafetyAdasEvent {
    pub valid_mask: u32,
    pub occupant_flags: u8,
    pub rcm_ril_req: u8,
    pub ocs_status: u8,
    pub pad_ind: u8,
    pub bsm_warn_left: u8,
    pub bsm_warn_right: u8,
    pub bsm_status: u8,
    pub rcta_status: u8,
    pub bsm_rcta_flags: u8,
    pub tpms_lamp: u8,
    pub tpms_display: u8,
    pub tpms_buzzer: u8,
    pub dsc_active_flags: u8,
    pub abs_lamp: u8,
    pub slip_lamp: u8,
    pub scbs_status: u8,
    pub adas_lamps_acc_ldw_hbc: [u8; 3],
    pub adas_fault_flags: u8,
}

impl SafetyAdasEvent {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.valid_mask == 0
    }

    /// True when indirect ABS TPMS (`0x0120`) reports an active lamp, display warning, or buzzer.
    #[inline]
    pub const fn is_tpms_warning(&self) -> bool {
        (self.valid_mask & SAFETY_VALID_TPMS) != 0
            && (self.tpms_lamp != 0 || self.tpms_display != 0 || self.tpms_buzzer != 0)
    }

    #[inline]
    pub const fn is_bsm_left_alert(&self) -> bool {
        (self.valid_mask & SAFETY_VALID_BSM) != 0 && self.bsm_warn_left != 0
    }

    #[inline]
    pub const fn is_bsm_right_alert(&self) -> bool {
        (self.valid_mask & SAFETY_VALID_BSM) != 0 && self.bsm_warn_right != 0
    }

    #[inline]
    pub const fn is_airbag_warning(&self) -> bool {
        (self.valid_mask & SAFETY_VALID_RCM) != 0
            && ((self.occupant_flags
                & (OCCUPANT_AIRBAG_WARN | OCCUPANT_DEPLOY_FRONT | OCCUPANT_DEPLOY_REAR))
                != 0
                || self.rcm_ril_req != 0)
    }

    /// Driver seatbelt buckle state (`Some(true)` = buckled, `Some(false)` = unbuckled, `None` =
    /// `0x010D` not yet observed).
    #[inline]
    pub const fn driver_seatbelt_buckled(&self) -> Option<bool> {
        if (self.valid_mask & SAFETY_VALID_RCM) != 0 {
            Some((self.occupant_flags & OCCUPANT_BUCKLE_DRIVER) != 0)
        } else {
            None
        }
    }

    /// Front passenger seatbelt buckle state (`Some(true)` = buckled, `Some(false)` = unbuckled,
    /// `None` = `0x010D` not yet observed).
    #[inline]
    pub const fn passenger_seatbelt_buckled(&self) -> Option<bool> {
        if (self.valid_mask & SAFETY_VALID_RCM) != 0 {
            Some((self.occupant_flags & OCCUPANT_BUCKLE_PASSENGER) != 0)
        } else {
            None
        }
    }

    /// Merge all fields covered by `delta.valid_mask` into `self` without clobbering unrelated
    /// source groups (e.g., `0x010C` SCBS faults never overwrite `0x010E` or `0x0151` fault bits).
    pub fn merge_from(&mut self, delta: &Self) {
        let m = delta.valid_mask;
        if m == 0 {
            return;
        }
        if (m & SAFETY_VALID_RCM) != 0 {
            self.occupant_flags = delta.occupant_flags;
            self.rcm_ril_req = delta.rcm_ril_req;
            self.ocs_status = delta.ocs_status;
            self.pad_ind = delta.pad_ind;
        }
        if (m & SAFETY_VALID_BSM) != 0 {
            self.bsm_warn_left = delta.bsm_warn_left;
            self.bsm_warn_right = delta.bsm_warn_right;
            self.bsm_status = delta.bsm_status;
            self.rcta_status = delta.rcta_status;
            self.bsm_rcta_flags = delta.bsm_rcta_flags;
        }
        if (m & SAFETY_VALID_TPMS) != 0 {
            self.tpms_lamp = delta.tpms_lamp;
            self.tpms_display = delta.tpms_display;
            self.tpms_buzzer = delta.tpms_buzzer;
        }
        if (m & SAFETY_VALID_DSC) != 0 {
            self.dsc_active_flags = delta.dsc_active_flags;
            self.abs_lamp = delta.abs_lamp;
            self.slip_lamp = delta.slip_lamp;
        }
        if (m & SAFETY_VALID_SCBS) != 0 {
            self.scbs_status = delta.scbs_status;
            let scbs_bits =
                ADAS_FAULT_SCBS_UNAVAIL | ADAS_FAULT_SCBS_BLOCKED | ADAS_FAULT_CAM_OVERTEMP;
            self.adas_fault_flags =
                (self.adas_fault_flags & !scbs_bits) | (delta.adas_fault_flags & scbs_bits);
        }
        if (m & SAFETY_VALID_SMARTBRAKE) != 0 {
            self.adas_lamps_acc_ldw_hbc = delta.adas_lamps_acc_ldw_hbc;
            let sb_bits = ADAS_FAULT_ACC_FAIL | ADAS_FAULT_PCS_FAIL;
            self.adas_fault_flags =
                (self.adas_fault_flags & !sb_bits) | (delta.adas_fault_flags & sb_bits);
        }
        if (m & SAFETY_VALID_CCM) != 0 {
            let ccm_bits = ADAS_FAULT_RADAR_BLOCKED | ADAS_FAULT_DRSS_FAIL;
            self.adas_fault_flags =
                (self.adas_fault_flags & !ccm_bits) | (delta.adas_fault_flags & ccm_bits);
        }
        self.valid_mask |= m;
    }
}

/// Observed GCC/HEC block presence bits for [`VehicleCapabilitiesEvent::observed_blocks_mask`]
/// (`MZD_VEH_CAP_BLK_*` in `sdk/include/mzd.h`).
pub const VEH_CAP_BLK_BF01: u32 = 1 << 0;
pub const VEH_CAP_BLK_BF02: u32 = 1 << 1;
pub const VEH_CAP_BLK_BF03: u32 = 1 << 2;
pub const VEH_CAP_BLK_BF04: u32 = 1 << 3;
pub const VEH_CAP_BLK_BF05: u32 = 1 << 4;
pub const VEH_CAP_BLK_BF06: u32 = 1 << 5;
pub const VEH_CAP_BLK_BF07: u32 = 1 << 6;
pub const VEH_CAP_BLK_BF08: u32 = 1 << 7;
pub const VEH_CAP_BLK_BF09: u32 = 1 << 8;
pub const VEH_CAP_BLK_BF10: u32 = 1 << 9;
pub const VEH_CAP_BLK_BF11_P1: u32 = 1 << 10;
pub const VEH_CAP_BLK_BF11_P2: u32 = 1 << 11;
pub const VEH_CAP_BLK_C103: u32 = 1 << 12;
pub const VEH_CAP_BLK_C104: u32 = 1 << 13;
pub const VEH_CAP_BLK_HEC_0134: u32 = 1 << 14;
pub const VEH_CAP_BLK_WIPER_0101: u32 = 1 << 15;

const VEH_CAP_BLK_KNOWN: u32 = VEH_CAP_BLK_BF01
    | VEH_CAP_BLK_BF02
    | VEH_CAP_BLK_BF03
    | VEH_CAP_BLK_BF04
    | VEH_CAP_BLK_BF05
    | VEH_CAP_BLK_BF06
    | VEH_CAP_BLK_BF07
    | VEH_CAP_BLK_BF08
    | VEH_CAP_BLK_BF09
    | VEH_CAP_BLK_BF10
    | VEH_CAP_BLK_BF11_P1
    | VEH_CAP_BLK_BF11_P2
    | VEH_CAP_BLK_C103
    | VEH_CAP_BLK_C104
    | VEH_CAP_BLK_HEC_0134
    | VEH_CAP_BLK_WIPER_0101;

/// As-built feature capability bits for [`VehicleCapabilitiesEvent::feature_flags`]
/// (`MZD_VEH_CAP_FEAT_*` in `sdk/include/mzd.h`).
pub const VEH_CAP_FEAT_BOSE: u32 = 1 << 0;
pub const VEH_CAP_FEAT_BSM: u32 = 1 << 1;
pub const VEH_CAP_FEAT_IELOOP: u32 = 1 << 2;
pub const VEH_CAP_FEAT_BISG: u32 = 1 << 3;
pub const VEH_CAP_FEAT_HUD_ACTIVE: u32 = 1 << 4;
pub const VEH_CAP_FEAT_DRIVER_ID_UI: u32 = 1 << 5;
pub const VEH_CAP_FEAT_PSM: u32 = 1 << 6;
pub const VEH_CAP_FEAT_MRCC_PCS: u32 = 1 << 7;
pub const VEH_CAP_FEAT_FSC_LKA: u32 = 1 << 8;
pub const VEH_CAP_FEAT_AUTO_LIGHT_OFF: u32 = 1 << 9;
pub const VEH_CAP_FEAT_CARPLAY_OEM: u32 = 1 << 10;
pub const VEH_CAP_FEAT_AA_OEM: u32 = 1 << 11;
pub const VEH_CAP_FEAT_TOP_VIEW: u32 = 1 << 12;
pub const VEH_CAP_FEAT_REAR_WIDE_VIEW: u32 = 1 << 13;
pub const VEH_CAP_FEAT_LHD: u32 = 1 << 14;

/// Normalized Mazda Gen-1 as-built and trim capability snapshot
/// (`EvtVehicleCapabilities`, `0x0018`, fixed 32 B C-ABI `struct mzd_evt_vehicle_capabilities`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
///
/// Every bit in [`Self::observed_blocks_mask`] (`VEH_CAP_BLK_*`) records which GCC (`0x0123`),
/// HEC (`0x0134`), or wiper (`0x0101`) capability blocks have actually been observed on the bus,
/// so Guests can cleanly distinguish an unobserved option from an explicitly unequipped option.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VehicleCapabilitiesEvent {
    pub observed_blocks_mask: u32,
    pub feature_flags: u32,
    pub vehicle_type: u16,
    pub tire_circumference_mm: u16,
    pub brand: u8,
    pub body_style: u8,
    pub fuel_capability: u8,
    pub gearbox_type: u8,
    pub amp_type: u8,
    pub bsm_type: u8,
    pub regen_type: u8,
    pub pcs_mrcc_type: u8,
    pub psm_type: u8,
    pub hud_type: u8,
    pub destination_region: u8,
    pub drive_type: u8,
}

impl VehicleCapabilitiesEvent {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        (self.observed_blocks_mask & VEH_CAP_BLK_KNOWN) == 0
    }

    #[inline]
    pub const fn has_block(&self, block_bit: u32) -> bool {
        (self.observed_blocks_mask & block_bit) != 0
    }

    #[inline]
    pub const fn has_feature(&self, feat_bit: u32) -> bool {
        (self.feature_flags & feat_bit) != 0
    }

    /// Bose external amplifier presence (`0x0123 BF10 p[7] == 2`), `None` if `BF10` unobserved.
    #[inline]
    pub const fn has_bose_amp(&self) -> Option<bool> {
        if self.has_block(VEH_CAP_BLK_BF10) {
            Some(self.has_feature(VEH_CAP_FEAT_BOSE))
        } else {
            None
        }
    }

    /// Blind-Spot Monitoring presence (`0x0123 BF07 p[6]`), `None` if `BF07` unobserved.
    #[inline]
    pub const fn has_bsm(&self) -> Option<bool> {
        if self.has_block(VEH_CAP_BLK_BF07) {
            Some(self.has_feature(VEH_CAP_FEAT_BSM))
        } else {
            None
        }
    }

    /// i-ELOOP capacitor regen presence (`0x0123 BF10 p[2] == 2`), `None` if `BF10` unobserved.
    #[inline]
    pub const fn has_ieloop(&self) -> Option<bool> {
        if self.has_block(VEH_CAP_BLK_BF10) {
            Some(self.has_feature(VEH_CAP_FEAT_IELOOP))
        } else {
            None
        }
    }

    /// Active Driving Display (HUD) active state (`0x0134 p[10]`), `None` if `0x0134` unobserved.
    #[inline]
    pub const fn has_hud_active(&self) -> Option<bool> {
        if self.has_block(VEH_CAP_BLK_HEC_0134) {
            Some(self.has_feature(VEH_CAP_FEAT_HUD_ACTIVE))
        } else {
            None
        }
    }

    /// Parking Sensor Module (PSM) presence (`0x0123 BF04 p[7]`), `None` if `BF04` unobserved.
    #[inline]
    pub const fn has_psm(&self) -> Option<bool> {
        if self.has_block(VEH_CAP_BLK_BF04) {
            Some(self.has_feature(VEH_CAP_FEAT_PSM))
        } else {
            None
        }
    }

    /// Left-hand-drive steering location (`0x0123 C103 p[8] == 0x01`), `None` if `C103` unobserved.
    #[inline]
    pub const fn is_lhd(&self) -> Option<bool> {
        if self.has_block(VEH_CAP_BLK_C103) {
            Some(self.has_feature(VEH_CAP_FEAT_LHD))
        } else {
            None
        }
    }

    /// Factory tire circumference in millimeters (`0x0123 C104`, rejecting `0` and `0xFFFF` SNA).
    #[inline]
    pub const fn tire_circumference_mm(&self) -> Option<u16> {
        if self.has_block(VEH_CAP_BLK_C104)
            && self.tire_circumference_mm != 0
            && self.tire_circumference_mm != u16::MAX
        {
            Some(self.tire_circumference_mm)
        } else {
            None
        }
    }

    /// Merge all fields and feature bits owned by blocks present in `delta.observed_blocks_mask`
    /// into `self` without clobbering unrelated blocks or feature bits.
    ///
    /// Unknown upper bits outside `VEH_CAP_BLK_BF01..=VEH_CAP_BLK_WIPER_0101` are ignored, and
    /// `0xBF01` always takes precedence over `0xBF11` Page 1 for `destination_region`.
    pub fn merge_from(&mut self, delta: &Self) {
        let m = delta.observed_blocks_mask & VEH_CAP_BLK_KNOWN;
        if m == 0 {
            return;
        }
        let mut accepted = 0u32;

        if (m & VEH_CAP_BLK_BF01) != 0 {
            self.destination_region = delta.destination_region;
            self.drive_type = delta.drive_type;
            accepted |= VEH_CAP_BLK_BF01;
        }
        if (m & VEH_CAP_BLK_BF02) != 0 {
            accepted |= VEH_CAP_BLK_BF02;
        }
        if (m & VEH_CAP_BLK_BF03) != 0 {
            accepted |= VEH_CAP_BLK_BF03;
        }
        if (m & VEH_CAP_BLK_BF04) != 0 {
            self.psm_type = delta.psm_type;
            let bits = VEH_CAP_FEAT_PSM;
            self.feature_flags = (self.feature_flags & !bits) | (delta.feature_flags & bits);
            accepted |= VEH_CAP_BLK_BF04;
        }
        if (m & VEH_CAP_BLK_BF05) != 0 {
            self.pcs_mrcc_type = delta.pcs_mrcc_type;
            let bits = VEH_CAP_FEAT_MRCC_PCS;
            self.feature_flags = (self.feature_flags & !bits) | (delta.feature_flags & bits);
            accepted |= VEH_CAP_BLK_BF05;
        }
        if (m & VEH_CAP_BLK_BF06) != 0 {
            let bits = VEH_CAP_FEAT_FSC_LKA;
            self.feature_flags = (self.feature_flags & !bits) | (delta.feature_flags & bits);
            accepted |= VEH_CAP_BLK_BF06;
        }
        if (m & VEH_CAP_BLK_BF07) != 0 {
            self.bsm_type = delta.bsm_type;
            let bits = VEH_CAP_FEAT_BSM;
            self.feature_flags = (self.feature_flags & !bits) | (delta.feature_flags & bits);
            accepted |= VEH_CAP_BLK_BF07;
        }
        if (m & VEH_CAP_BLK_BF08) != 0 {
            accepted |= VEH_CAP_BLK_BF08;
        }
        if (m & VEH_CAP_BLK_BF09) != 0 {
            accepted |= VEH_CAP_BLK_BF09;
        }
        if (m & VEH_CAP_BLK_BF10) != 0 {
            self.amp_type = delta.amp_type;
            self.regen_type = delta.regen_type;
            let bits = VEH_CAP_FEAT_BOSE | VEH_CAP_FEAT_IELOOP | VEH_CAP_FEAT_BISG;
            self.feature_flags = (self.feature_flags & !bits) | (delta.feature_flags & bits);
            accepted |= VEH_CAP_BLK_BF10;
        }
        if (m & VEH_CAP_BLK_BF11_P1) != 0 {
            let bits = VEH_CAP_FEAT_DRIVER_ID_UI
                | VEH_CAP_FEAT_CARPLAY_OEM
                | VEH_CAP_FEAT_TOP_VIEW
                | VEH_CAP_FEAT_REAR_WIDE_VIEW;
            self.feature_flags = (self.feature_flags & !bits) | (delta.feature_flags & bits);
            if (self.observed_blocks_mask & VEH_CAP_BLK_BF01) == 0 && (m & VEH_CAP_BLK_BF01) == 0 {
                self.destination_region = delta.destination_region;
            }
            accepted |= VEH_CAP_BLK_BF11_P1;
        }
        if (m & VEH_CAP_BLK_BF11_P2) != 0 {
            let bits = VEH_CAP_FEAT_AA_OEM;
            self.feature_flags = (self.feature_flags & !bits) | (delta.feature_flags & bits);
            accepted |= VEH_CAP_BLK_BF11_P2;
        }
        if (m & VEH_CAP_BLK_C103) != 0 {
            self.brand = delta.brand;
            self.vehicle_type = delta.vehicle_type;
            self.fuel_capability = delta.fuel_capability;
            self.body_style = delta.body_style;
            self.gearbox_type = delta.gearbox_type;
            let bits = VEH_CAP_FEAT_LHD;
            self.feature_flags = (self.feature_flags & !bits) | (delta.feature_flags & bits);
            accepted |= VEH_CAP_BLK_C103;
        }
        if (m & VEH_CAP_BLK_C104) != 0
            && delta.tire_circumference_mm != 0
            && delta.tire_circumference_mm != u16::MAX
        {
            self.tire_circumference_mm = delta.tire_circumference_mm;
            accepted |= VEH_CAP_BLK_C104;
        }
        if (m & VEH_CAP_BLK_HEC_0134) != 0 {
            self.hud_type = delta.hud_type;
            let bits = VEH_CAP_FEAT_HUD_ACTIVE;
            self.feature_flags = (self.feature_flags & !bits) | (delta.feature_flags & bits);
            accepted |= VEH_CAP_BLK_HEC_0134;
        }
        if (m & VEH_CAP_BLK_WIPER_0101) != 0 {
            let bits = VEH_CAP_FEAT_AUTO_LIGHT_OFF;
            self.feature_flags = (self.feature_flags & !bits) | (delta.feature_flags & bits);
            accepted |= VEH_CAP_BLK_WIPER_0101;
        }

        self.observed_blocks_mask |= accepted;
    }
}
