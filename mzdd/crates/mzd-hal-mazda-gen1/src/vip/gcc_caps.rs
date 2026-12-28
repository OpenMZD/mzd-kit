// SPDX-License-Identifier: GPL-3.0-or-later
//! As-built `0x0123` GCC trim block projection into [`VehicleCapabilitiesEvent`] (`0x0018`).

use super::gcc::GccTelemetryFrame;
use mzd_protocol::{
    VehicleCapabilitiesEvent, VEH_CAP_BLK_BF01, VEH_CAP_BLK_BF02, VEH_CAP_BLK_BF03,
    VEH_CAP_BLK_BF04, VEH_CAP_BLK_BF05, VEH_CAP_BLK_BF06, VEH_CAP_BLK_BF07, VEH_CAP_BLK_BF08,
    VEH_CAP_BLK_BF09, VEH_CAP_BLK_BF10, VEH_CAP_BLK_BF11_P1, VEH_CAP_BLK_BF11_P2, VEH_CAP_BLK_C103,
    VEH_CAP_BLK_C104, VEH_CAP_FEAT_AA_OEM, VEH_CAP_FEAT_BISG, VEH_CAP_FEAT_BOSE, VEH_CAP_FEAT_BSM,
    VEH_CAP_FEAT_CARPLAY_OEM, VEH_CAP_FEAT_DRIVER_ID_UI, VEH_CAP_FEAT_FSC_LKA, VEH_CAP_FEAT_IELOOP,
    VEH_CAP_FEAT_LHD, VEH_CAP_FEAT_MRCC_PCS, VEH_CAP_FEAT_PSM, VEH_CAP_FEAT_REAR_WIDE_VIEW,
    VEH_CAP_FEAT_TOP_VIEW,
};

fn cap_from_dest_drive(
    destination_region: Option<u8>,
    drive_type: Option<u8>,
) -> Option<VehicleCapabilitiesEvent> {
    let (Some(destination_region), Some(drive_type)) = (destination_region, drive_type) else {
        return None;
    };
    Some(VehicleCapabilitiesEvent {
        observed_blocks_mask: VEH_CAP_BLK_BF01,
        destination_region,
        drive_type,
        ..VehicleCapabilitiesEvent::default()
    })
}

fn cap_from_fsc_rvm_lka(
    fsc_type: Option<u8>,
    lka_type: Option<u8>,
) -> Option<VehicleCapabilitiesEvent> {
    let has_fsc_lka = matches!(fsc_type, Some(1..=0xfe)) || matches!(lka_type, Some(1..=0xfe));
    if !has_fsc_lka && (fsc_type.is_none() || lka_type.is_none()) {
        return None;
    }
    Some(VehicleCapabilitiesEvent {
        observed_blocks_mask: VEH_CAP_BLK_BF06,
        feature_flags: if has_fsc_lka { VEH_CAP_FEAT_FSC_LKA } else { 0 },
        ..VehicleCapabilitiesEvent::default()
    })
}

fn cap_from_regen_amp_roof(
    regen_type: Option<u8>,
    amp_type: Option<u8>,
    bisg_type: Option<u8>,
) -> Option<VehicleCapabilitiesEvent> {
    let (Some(regen_type), Some(amp_type), Some(bisg_type)) = (regen_type, amp_type, bisg_type)
    else {
        return None;
    };
    let mut feat = 0u32;
    if amp_type == 2 {
        feat |= VEH_CAP_FEAT_BOSE;
    }
    if regen_type == 2 {
        feat |= VEH_CAP_FEAT_IELOOP;
    }
    if (1..=0xfe).contains(&bisg_type) {
        feat |= VEH_CAP_FEAT_BISG;
    }
    Some(VehicleCapabilitiesEvent {
        observed_blocks_mask: VEH_CAP_BLK_BF10,
        feature_flags: feat,
        amp_type,
        regen_type,
        ..VehicleCapabilitiesEvent::default()
    })
}

fn cap_from_cmu_connectivity_p1(
    top_view: Option<bool>,
    rear_wide_view: Option<bool>,
    destination_1: Option<u8>,
    driver_id_ui: Option<bool>,
    carplay_oem: Option<bool>,
) -> Option<VehicleCapabilitiesEvent> {
    let (
        Some(top_view),
        Some(rear_wide_view),
        Some(destination_1),
        Some(driver_id_ui),
        Some(carplay_oem),
    ) = (
        top_view,
        rear_wide_view,
        destination_1,
        driver_id_ui,
        carplay_oem,
    )
    else {
        return None;
    };
    let mut feat = 0u32;
    if top_view {
        feat |= VEH_CAP_FEAT_TOP_VIEW;
    }
    if rear_wide_view {
        feat |= VEH_CAP_FEAT_REAR_WIDE_VIEW;
    }
    if driver_id_ui {
        feat |= VEH_CAP_FEAT_DRIVER_ID_UI;
    }
    if carplay_oem {
        feat |= VEH_CAP_FEAT_CARPLAY_OEM;
    }
    Some(VehicleCapabilitiesEvent {
        observed_blocks_mask: VEH_CAP_BLK_BF11_P1,
        feature_flags: feat,
        destination_region: destination_1,
        ..VehicleCapabilitiesEvent::default()
    })
}

fn cap_from_vehicle_spec(
    brand: Option<u8>,
    vehicle_type: Option<u16>,
    engine_fuel_cap: Option<u8>,
    body_style: Option<u8>,
    gearbox_type: Option<u8>,
    steering_wheel_location: Option<u8>,
) -> Option<VehicleCapabilitiesEvent> {
    let (
        Some(brand),
        Some(vehicle_type),
        Some(fuel_capability),
        Some(body_style),
        Some(gearbox_type),
        Some(steering_wheel_location),
    ) = (
        brand,
        vehicle_type,
        engine_fuel_cap,
        body_style,
        gearbox_type,
        steering_wheel_location,
    )
    else {
        return None;
    };
    Some(VehicleCapabilitiesEvent {
        observed_blocks_mask: VEH_CAP_BLK_C103,
        feature_flags: if steering_wheel_location == 0x01 {
            VEH_CAP_FEAT_LHD
        } else {
            0
        },
        vehicle_type,
        brand,
        body_style,
        fuel_capability,
        gearbox_type,
        ..VehicleCapabilitiesEvent::default()
    })
}

impl GccTelemetryFrame {
    /// Translate as-built / trim GCC sub-blocks (`0xBF01..=0xBF11`, `0xC103`, `0xC104`) into a
    /// partial [`VehicleCapabilitiesEvent`] delta (`EvtVehicleCapabilities`, `0x0018`).
    pub fn to_capabilities_delta(&self) -> Option<VehicleCapabilitiesEvent> {
        match *self {
            Self::DestDrive {
                destination_region,
                drive_type,
            } => cap_from_dest_drive(destination_region, drive_type),
            Self::ChassisDsc => Some(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_BF02,
                ..VehicleCapabilitiesEvent::default()
            }),
            Self::LightLiftgate => Some(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_BF03,
                ..VehicleCapabilitiesEvent::default()
            }),
            Self::EpasPsm { psm_type } => Some(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_BF04,
                feature_flags: if psm_type != 0 { VEH_CAP_FEAT_PSM } else { 0 },
                psm_type,
                ..VehicleCapabilitiesEvent::default()
            }),
            Self::PcsMrcc { pcs_mrcc_type } => Some(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_BF05,
                feature_flags: if pcs_mrcc_type != 0 {
                    VEH_CAP_FEAT_MRCC_PCS
                } else {
                    0
                },
                pcs_mrcc_type,
                ..VehicleCapabilitiesEvent::default()
            }),
            Self::FscRvmLka {
                fsc_type, lka_type, ..
            } => cap_from_fsc_rvm_lka(fsc_type, lka_type),
            Self::AcuBsm { bsm_type } => Some(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_BF07,
                feature_flags: if bsm_type != 0 { VEH_CAP_FEAT_BSM } else { 0 },
                bsm_type,
                ..VehicleCapabilitiesEvent::default()
            }),
            Self::HvacEatc => Some(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_BF08,
                ..VehicleCapabilitiesEvent::default()
            }),
            Self::AscIca { .. } => Some(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_BF09,
                ..VehicleCapabilitiesEvent::default()
            }),
            Self::RegenAmpRoof {
                regen_type,
                amp_type,
                bisg_type,
            } => cap_from_regen_amp_roof(regen_type, amp_type, bisg_type),
            Self::CmuConnectivityPage1 {
                top_view,
                rear_wide_view,
                destination_1,
                driver_id_ui,
                carplay_oem,
            } => cap_from_cmu_connectivity_p1(
                top_view,
                rear_wide_view,
                destination_1,
                driver_id_ui,
                carplay_oem,
            ),
            Self::CmuConnectivityPage2 { android_auto_oem } => Some(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_BF11_P2,
                feature_flags: if android_auto_oem {
                    VEH_CAP_FEAT_AA_OEM
                } else {
                    0
                },
                ..VehicleCapabilitiesEvent::default()
            }),
            Self::VehicleSpec {
                brand,
                vehicle_type,
                engine_fuel_cap,
                body_style,
                gearbox_type,
                steering_wheel_location,
            } => cap_from_vehicle_spec(
                brand,
                vehicle_type,
                engine_fuel_cap,
                body_style,
                gearbox_type,
                steering_wheel_location,
            ),
            Self::TireCircumference {
                tire_circumference_mm,
            } => Some(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_C104,
                tire_circumference_mm,
                ..VehicleCapabilitiesEvent::default()
            }),
            Self::DiagIgTimer { .. }
            | Self::RuntimeVoltage { .. }
            | Self::OdometerAmbient { .. } => None,
        }
    }
}
