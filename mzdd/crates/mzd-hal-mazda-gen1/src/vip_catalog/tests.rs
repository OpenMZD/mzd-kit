// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::vip;

#[test]
fn catalog_is_strictly_sorted_unique_and_within_10bit_range() {
    assert!(!VIP_MSG_CATALOG.is_empty());
    let mut prev: Option<u16> = None;
    for entry in VIP_MSG_CATALOG {
        assert!(
            entry.msg_id <= 0x03ff,
            "MsgID 0x{:04x} exceeds 10-bit VIP range",
            entry.msg_id
        );
        assert!(!entry.name.is_empty());
        assert!(!entry.summary.is_empty());
        if let Some(p) = prev {
            assert!(
                entry.msg_id > p,
                "VIP_MSG_CATALOG must be strictly ascending: 0x{:04x} <= 0x{:04x}",
                entry.msg_id,
                p
            );
        }
        prev = Some(entry.msg_id);
    }
}

#[test]
fn catalog_covers_all_core_vip_constants_and_explicit_observed_unknowns() {
    for &id in CORE_IDS {
        assert!(
            lookup_vip_msg(id).is_some(),
            "core VIP MsgID 0x{id:04x} missing from VIP_MSG_CATALOG"
        );
    }

    assert_catalog_observed_provenance();
    assert_catalog_framing_and_switch_invariants();
}

fn assert_catalog_observed_provenance() {
    // All 116 live-vehicle RX MsgIDs in the 31-drive baseline corpus are now identified
    // (0 ObservedUnknown entries remain; ObservedUnknown stays in the enum for future frames).
    assert_eq!(
        VIP_MSG_CATALOG
            .iter()
            .filter(|e| e.provenance == VipProvenance::ObservedUnknown)
            .count(),
        0
    );
    let cpu_idle = lookup_vip_msg(0x0039).expect("0x0039 must be cataloged");
    assert!(cpu_idle.car_observed);
    assert_eq!(cpu_idle.provenance, VipProvenance::VerifiedOnCar);
    assert_eq!(cpu_idle.name, "VipCpuIdleCounter");

    let tau_fail = lookup_vip_msg(0x01af).expect("0x01AF must be cataloged");
    assert!(tau_fail.car_observed);
    assert_eq!(tau_fail.provenance, VipProvenance::ObservedOnCarUnverified);
    assert_eq!(tau_fail.name, "TauRoutineFailureStatus");

    let dcdc = lookup_vip_msg(vip::MSG_DCDC_CONTROL).expect("0x0153 must be cataloged");
    assert!(dcdc.car_observed);
    assert_eq!(dcdc.provenance, VipProvenance::VerifiedOnCar);
    assert_eq!(dcdc.name, "DcdcControl");

    for id in [0x010b, 0x0116, 0x0169, 0x0174] {
        assert_eq!(
            lookup_vip_msg(id).unwrap().provenance,
            VipProvenance::VerifiedOnCar
        );
    }
    assert_eq!(lookup_vip_msg(0x005a).unwrap().dir, VipDirection::BiDi);
    assert_eq!(
        lookup_vip_msg(0x005b).unwrap().name,
        "GnssBoardTypeNotifyTx"
    );
    assert_eq!(lookup_vip_msg(0x0144).unwrap().dir, VipDirection::BiDi);
    assert_eq!(lookup_vip_msg(0x022a).unwrap().name, "DiagGnssAntennaDtc");
    assert_eq!(lookup_vip_msg(0x0236).unwrap().name, "DiagFaultStatusResp");
    assert_eq!(
        lookup_vip_msg(0x0176).unwrap().provenance,
        VipProvenance::DecodedStaticUnverified
    );
    assert_eq!(lookup_vip_msg(0x0131).unwrap().dir, VipDirection::BiDi);
    assert_eq!(lookup_vip_msg(0x0145).unwrap().dir, VipDirection::Tx);
}

fn assert_catalog_framing_and_switch_invariants() {
    // Complete sorted catalog covering all 220 VIP->host emitters + all 47 host->VIP dispatchers:
    assert_eq!(VIP_MSG_CATALOG.len(), 311);
    assert_eq!(
        lookup_vip_msg(0x004c).unwrap().name,
        "AuxPeripheralEnableTx"
    );
    assert_eq!(lookup_vip_msg(0x016f).unwrap().dir, VipDirection::BiDi);
    assert_eq!(lookup_vip_msg(0x017a).unwrap().dir, VipDirection::BiDi);
    assert_eq!(lookup_vip_msg(0x0211).unwrap().name, "DiagAuxCmdTx");
    for id in [0x014b, 0x01a4] {
        assert_eq!(lookup_vip_msg(id).unwrap().framing, VipFraming::PidMaskCont);
    }
    // Verify 1-byte/1-byte-chunked RX frames are never misclassified as 2-byte ModeData
    // (0x0123 is the sole pure-RX 2-byte ModeData frame).
    for id in [0x016c, 0x0173, 0x017d, 0x01d4] {
        assert_eq!(lookup_vip_msg(id).unwrap().framing, VipFraming::Raw);
    }
    for id in [
        0x017f, 0x018a, 0x018c, 0x0191, 0x0194, 0x019e, 0x01a0, 0x01da, 0x01de, 0x01df,
    ] {
        assert_eq!(lookup_vip_msg(id).unwrap().framing, VipFraming::PidMask1B);
    }
    let pure_rx_mode_data: Vec<u16> = VIP_MSG_CATALOG
        .iter()
        .filter(|e| e.dir == VipDirection::Rx && e.framing == VipFraming::ModeData)
        .map(|e| e.msg_id)
        .collect();
    assert_eq!(pure_rx_mode_data, vec![0x0123]);
    for (id, expected) in [
        (0x008b, "SwcVolDown"),
        (0x008c, "SwcVolUp"),
        (0x0091, "SwcVolDownAlt"),
        (0x0092, "SwcTrackNextAlt"),
        (0x0093, "SwcTrackPrevAlt"),
        (0x0094, "VolumeKnobMute"),
        (0x00a7, "KeyMusic"),
        (0x00a9, "KeyFavorites"),
        (0x00b6, "KeyFavoritesCompat"),
    ] {
        assert_eq!(lookup_vip_msg(id).unwrap().name, expected);
    }
    assert!(lookup_vip_msg(0x00a7).unwrap().car_observed);
}

#[test]
fn vip_rs_msg_constants_match_catalog_and_direction() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let constants_src = std::fs::read_to_string(manifest_dir.join("src/vip/constants.rs"))
        .expect("read src/vip/constants.rs");

    let mut prod_paths = vec![manifest_dir.join("src/vip.rs")];
    for entry in std::fs::read_dir(manifest_dir.join("src/vip")).expect("read src/vip dir") {
        let path = entry.expect("dir entry").path();
        if path.is_file()
            && path.extension().and_then(|s| s.to_str()) == Some("rs")
            && path.file_name().and_then(|s| s.to_str()) != Some("tests.rs")
        {
            prod_paths.push(path);
        }
    }
    prod_paths.sort();
    assert!(
        prod_paths.len() >= 15,
        "expected >= 15 production vip/*.rs files, found {}",
        prod_paths.len()
    );

    let mut prod_vip = String::new();
    for path in &prod_paths {
        let src = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let head = src
            .split_once("#[cfg(test)]")
            .map_or(src.as_str(), |(h, _)| h);
        prod_vip.push_str(head);
        prod_vip.push('\n');
    }

    let mut consts: Vec<(&str, u16)> = Vec::new();
    for line in constants_src.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("pub const MSG_") else {
            continue;
        };
        let Some((suffix, after_colon)) = rest.split_once(": u16 = ") else {
            continue;
        };
        let name_len = "MSG_".len() + suffix.len();
        let name = &trimmed["pub const ".len().."pub const ".len() + name_len];
        let hex_str = after_colon
            .trim()
            .trim_end_matches(';')
            .trim_start_matches("0x")
            .trim_start_matches("0X");
        let id = u16::from_str_radix(hex_str, 16)
            .unwrap_or_else(|e| panic!("bad hex constant for {name}: {after_colon} ({e})"));
        consts.push((name, id));
    }

    assert!(
        consts.len() >= 80,
        "expected >= 80 MSG_* constants in vip/constants.rs, found {}",
        consts.len()
    );

    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';

    for (name, id) in consts {
        let entry = lookup_vip_msg(id).unwrap_or_else(|| {
            panic!("vip/constants.rs constant {name} (0x{id:04X}) is missing from VIP_MSG_CATALOG")
        });

        // Check RX match-arm / struct-pattern usage (including multi-line `MSG_A |\n MSG_B =>`
        // arms and `msg_id: MSG_*` patterns).
        let used_rx = is_msg_used_as_rx(&prod_vip, name);

        // Check TX construction usage (`VipMessage::{new,empty,ascii_bool}(MSG_*` or `_TX` suffix).
        let mut used_tx = name.ends_with("_TX");
        for ctor in [
            "VipMessage::new(",
            "VipMessage::empty(",
            "VipMessage::ascii_bool(",
        ] {
            let mut pos = 0;
            while let Some(rel) = prod_vip[pos..].find(ctor) {
                let arg_start = pos + rel + ctor.len();
                let rest = prod_vip[arg_start..].trim_start();
                if let Some(after) = rest.strip_prefix(name) {
                    if after.as_bytes().first().is_none_or(|&b| !is_ident(b)) {
                        used_tx = true;
                        break;
                    }
                }
                pos = arg_start;
            }
            if used_tx {
                break;
            }
        }

        if used_rx {
            assert!(
                matches!(entry.dir, VipDirection::Rx | VipDirection::BiDi),
                "vip/* decodes {name} (0x{id:04X}) as RX, but VIP_MSG_CATALOG marks it {:?}",
                entry.dir
            );
        }
        if used_tx {
            assert!(
                matches!(entry.dir, VipDirection::Tx | VipDirection::BiDi),
                "vip/* transmits {name} (0x{id:04X}) as TX, but VIP_MSG_CATALOG marks it {:?}",
                entry.dir
            );
        }
    }

    // Regression check for multi-line RX match arms (`MSG_A |\n MSG_B =>` & `MSG_A\n | MSG_B =>`).
    let multi = "\
match id {\n\
MSG_FIRST |\n\
MSG_SECOND => handle(),\n\
MSG_THIRD\n\
    | MSG_FOURTH => handle(),\n\
}\n";
    assert!(is_msg_used_as_rx(multi, "MSG_FIRST"));
    assert!(is_msg_used_as_rx(multi, "MSG_SECOND"));
    assert!(is_msg_used_as_rx(multi, "MSG_THIRD"));
    assert!(is_msg_used_as_rx(multi, "MSG_FOURTH"));
    assert!(!is_msg_used_as_rx(multi, "MSG_ABSENT"));
}

fn is_msg_used_as_rx(src: &str, name: &str) -> bool {
    let mut pending_arm = String::new();
    for line in src.lines() {
        let code = line.split("//").next().unwrap_or("").trim();
        if code.is_empty() {
            continue;
        }
        if let Some((_, rhs)) = code.split_once("msg_id:") {
            if contains_ident(rhs, name) {
                return true;
            }
        }
        if let Some((lhs, _)) = code.split_once("=>") {
            if !pending_arm.is_empty() {
                pending_arm.push(' ');
            }
            pending_arm.push_str(lhs);
            let matched =
                contains_ident(&pending_arm, name) && !pending_arm.contains("VipMessage::");
            pending_arm.clear();
            if matched {
                return true;
            }
        } else if code.starts_with('|')
            || code.ends_with('|')
            || (!code.contains(';')
                && !code.contains('{')
                && !code.contains('}')
                && !code.contains('=')
                && code.starts_with("MSG_"))
        {
            if !pending_arm.is_empty() {
                pending_arm.push(' ');
            }
            pending_arm.push_str(code);
        } else {
            pending_arm.clear();
        }
    }
    false
}

fn contains_ident(haystack: &str, ident: &str) -> bool {
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let bytes = haystack.as_bytes();
    let mut pos = 0;
    while let Some(rel) = haystack[pos..].find(ident) {
        let start = pos + rel;
        let end = start + ident.len();
        let left_ok = start == 0 || !is_ident(bytes[start - 1]);
        let right_ok = end == bytes.len() || !is_ident(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        pos = end;
    }
    false
}

const CORE_IDS: &[u16] = &[
    vip::MSG_SYS_HELLO,
    vip::MSG_HB_RESP,
    vip::MSG_HB_REQ,
    vip::MSG_SYS_POWER_STATE,
    vip::MSG_POWER_HOLD,
    vip::MSG_POWER_MODE,
    vip::MSG_MIC_PWR_EN,
    vip::MSG_CAM_PWR_EN,
    vip::MSG_MAP_NORMAL_MODE,
    vip::MSG_MAP_POWERDOWN_READY,
    vip::MSG_ATOD_REQUEST_1,
    vip::MSG_ATOD_RESPONSE_1,
    vip::MSG_VOLUME_ROTARY_CW,
    vip::MSG_VOLUME_ROTARY_CCW,
    vip::MSG_COMMANDER_ROTARY_CW,
    vip::MSG_COMMANDER_ROTARY_CCW,
    vip::MSG_ALL_BUTTONS_RELEASED,
    vip::MSG_GPIO_STATUS,
    vip::MSG_CAN_DAY_MODE,
    vip::MSG_SAFE_SHUTDOWN,
    vip::MSG_CAN_IGNITION,
    vip::MSG_WHEEL_SPEED,
    vip::MSG_WIPER_LIGHTS_TURN_STATUS,
    vip::MSG_DSC_CONTROL_STATUS,
    vip::MSG_KEYLESS_CONTROL_STATUS,
    vip::MSG_POWERTRAIN_DATA,
    vip::MSG_EATC_SIS_GROUP,
    vip::MSG_SCBS_CONTROL_STATUS,
    vip::MSG_RCM_AIRBAG_SEATBELT_STATUS,
    vip::MSG_SMART_BRAKE_SYSTEM_STATUS,
    vip::MSG_BSM_BLIND_SPOT_STATUS,
    vip::MSG_REGEN_CONTROL,
    vip::MSG_HUD_TILT_STATUS,
    vip::MSG_HEC_ILLUMINATION_STATUS,
    vip::MSG_EPAS_CONTROL,
    vip::MSG_TRANS_GEAR_ENGINE_INFO,
    vip::MSG_HEC_MULTI_SWITCH_FUEL,
    vip::MSG_EATC_ENGINE_INFO,
    vip::MSG_TPMS_LAMP_CONTROL,
    vip::MSG_ENGINE_CONF,
    vip::MSG_GATEWAY_INFORMATION_1,
    vip::MSG_GCC_TELEMETRY,
    vip::MSG_HEC_DISP_CONFIG,
    vip::MSG_FSC2_CUSTOMIZE_TX,
    vip::MSG_RBCM_CUSTOMIZE_TX,
    vip::MSG_HEC_CUSTOMIZE_TX,
    vip::MSG_CMU_CONTROL,
    vip::MSG_NAVI_COMPASS_SIGNAL,
    vip::MSG_HUD_SETTINGS_TX,
    vip::MSG_HEC_DISP_STATUS,
    vip::MSG_SSU_CUSTOMIZE_TX,
    vip::MSG_HEC_CUSTOMISED_1,
    vip::MSG_RBCM_CUSTOMISED,
    vip::MSG_SSU_CUSTOMISED,
    vip::MSG_FSC2_CUSTOMISED,
    vip::MSG_CLUSTER_WARNINGS,
    vip::MSG_VBS_READY,
    vip::MSG_HUD_NAV_DISPLAY,
    vip::MSG_IELOOP_BARS,
    vip::MSG_IELOOP_TOTALS,
    vip::MSG_CCM_INFORMATION,
    vip::MSG_DCDC_CONTROL,
    vip::MSG_HUD_LANE_TSR,
    vip::MSG_PCM_WARNING_STATUS_2,
    vip::MSG_SISS_GROUP,
    vip::MSG_ENGINE_VEHICLE_THROTTLE,
    vip::MSG_SPI_COMM_READY,
    vip::MSG_HUD_BRIGHTNESS_STATUS,
    vip::MSG_FBCM_INFO_GROUP,
    vip::MSG_IGNITION_STATUS_5SEC,
    vip::MSG_HEC_CUSTOMISED_2,
    vip::MSG_IDM_CYL_STATE,
    vip::MSG_SMART_KEYLESS_KEY_ID,
    vip::MSG_HUD_CALIBRATION_STATUS,
    vip::MSG_HUD_AUTO_BRIGHT_STATUS,
    vip::MSG_IELOOP_FLOW,
    vip::MSG_CD_TEXT,
    vip::MSG_RADIO_CONTROL,
    vip::MSG_RADIO_FEATURES,
    vip::MSG_AM_VOLUME_MUTE,
    vip::MSG_AM_AUDIO_SETTINGS,
    vip::MSG_CD_FOLDER,
    vip::MSG_CD_LIST_REQ,
    vip::MSG_RADIO_TUNE_SEEK,
    vip::MSG_RADIO_LIST_REQ,
    vip::MSG_RADIO_LIST_ENTRY,
    vip::MSG_TAU_STATUS,
    vip::MSG_RADIO_RECEPTION,
    vip::MSG_RDS_STATUS,
    vip::MSG_TUNER_STATUS,
    vip::MSG_HD_STATUS,
    vip::MSG_HD_NEWS,
    vip::MSG_AMP_STATUS_2,
    vip::MSG_AMP_STATUS_1,
    vip::MSG_SOUND_SELECT_STATUS,
    vip::MSG_HD_SONG_REQ,
    vip::MSG_HD_SONG,
    vip::MSG_RADIO_DIRECT_CONTROL,
    vip::MSG_CD_COMMAND,
    vip::MSG_CD_LIST_ENTRY,
    vip::MSG_CD_STATUS,
    vip::MSG_CD_TEXT_REQ,
    vip::MSG_ENTERTAINMENT_MUTE_STATUS,
    vip::MSG_AM_SOURCE_SELECT,
    vip::MSG_HD_STATION_REQ,
    vip::MSG_HD_STATION,
    vip::MSG_CD_TIME,
    vip::MSG_CD_TEXT_AVAILABLE,
    vip::MSG_GENERIC_VIP_POLL_REQ,
    vip::MSG_AM_SET_LAST_MODE,
    vip::MSG_AM_GET_LAST_MODE,
    vip::MSG_LAST_MODE_STATUS,
    vip::MSG_AM_SET_VOL_MGR,
    vip::MSG_AM_GET_VOL_MGR,
    vip::MSG_AM_VOL_MGR_STATUS,
    vip::MSG_VIP_SELF_RESET,
    vip::MSG_POWER_HOLD_ACK,
];
