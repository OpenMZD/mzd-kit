// SPDX-License-Identifier: GPL-3.0-or-later
//! Backwards-compatibility & contract tests for additive Layer-1 `PROTOCOL_V1` extensions:
//! - Normalized `DisplayPowerMode` (`MzdStateShm` byte 40 + `HalEvent::Power` byte 5) with legacy fallback
//! - Opt-in Bluetooth pairing edge events (`EvtBtDeviceBonded` `0x0023`, `EvtBtPairingEnded` `0x0024`)
//!   shielded behind `GUEST_CAP_BT_PAIRING_EVENTS`
//! - `VEH_SETTING_DESC` (`0x0005`) signed `(min_val, max_val)` trim bounds + legacy fallback
//! - Canonical Mazda ADD HUD brightness normalization (`-20..=+20 <-> 0..=100%` + wire `0..=40`)

use mzd_protocol::{
    hud_brightness_pct_to_step, hud_brightness_pct_to_step_checked, hud_brightness_step_to_pct,
    hud_brightness_step_to_wire, hud_brightness_wire_to_step, AudioStream, BtPairingEndReason,
    CapabilitySupport, DisplayPowerMode, GuestStorageBacking, GuestStorageInfo, HalCommand,
    HalEvent, HalFlags, HalFrame, HalHello, HalOpcode, IgnitionState, MzdFlags, MzdHalHdr,
    MzdStateShm, PowerPhase, ProtocolError, SimInject, StateSnapshot, VehicleRegion,
    VehicleSettingDescriptor, VehicleSettingKey, VehicleSettingValue, AUDIO_FLAG_HAS_OUTPUT_READY,
    AUDIO_FLAG_OUTPUT_READY, GUEST_CAP_BT_PAIRING_EVENTS, GUEST_CAP_EXTENDED_TELEMETRY,
    HUD_BRIGHTNESS_STEP_MAX, HUD_BRIGHTNESS_STEP_MIN, HUD_BRIGHTNESS_WIRE_MAX, MZD_HAL_HDR_SIZE,
    POWER_FLAG_HAS_DISPLAY_MODE, VEH_SETTING_DESC_FLAG_HAS_BOUNDS,
};

#[test]
fn state_shm_display_power_mode_authoritative_and_legacy_fallback() {
    // Authoritative flag set -> byte 40 rules (even during AccOffDebounce crank ride-through).
    let mut shm = MzdStateShm {
        flags: MzdFlags::HAS_DISPLAY_POWER_MODE,
        power_phase: PowerPhase::AccOffDebounce as u8,
        display_power_mode: DisplayPowerMode::Awake as u8,
        ..MzdStateShm::default()
    };
    assert_eq!(shm.display_power_mode(), DisplayPowerMode::Awake);
    assert!(shm.is_display_awake());

    shm.display_power_mode = DisplayPowerMode::StealthDark as u8;
    assert_eq!(shm.display_power_mode(), DisplayPowerMode::StealthDark);
    assert!(!shm.is_display_awake());

    shm.display_power_mode = DisplayPowerMode::Quiescing as u8;
    assert_eq!(shm.display_power_mode(), DisplayPowerMode::Quiescing);
    assert!(!shm.is_display_awake());

    // Round-trip through 16-word seqlock storage preserves byte 40 cleanly.
    let words = shm.to_words();
    let rt = MzdStateShm::from_words(&words);
    assert_eq!(rt.display_power_mode, DisplayPowerMode::Quiescing as u8);
    assert_eq!(rt.display_power_mode(), DisplayPowerMode::Quiescing);

    // Legacy daemon (bit 22 unset, byte 40 = 0): automatically derives from flags/power_phase.
    let legacy_prewake = MzdStateShm {
        flags: MzdFlags::STEALTH_DARK | MzdFlags::PREWAKE_ACTIVE,
        power_phase: PowerPhase::PreWake as u8,
        display_power_mode: 0,
        ..MzdStateShm::default()
    };
    assert_eq!(
        legacy_prewake.display_power_mode(),
        DisplayPowerMode::StealthDark
    );

    let legacy_crank = MzdStateShm {
        flags: 0,
        power_phase: PowerPhase::AccOffDebounce as u8,
        display_power_mode: 0,
        ..MzdStateShm::default()
    };
    assert_eq!(legacy_crank.display_power_mode(), DisplayPowerMode::Awake);

    let legacy_power_hold = MzdStateShm {
        flags: MzdFlags::POWER_HOLD_ACTIVE,
        power_phase: PowerPhase::PowerHold as u8,
        display_power_mode: 0,
        ..MzdStateShm::default()
    };
    assert_eq!(
        legacy_power_hold.display_power_mode(),
        DisplayPowerMode::Quiescing
    );

    // Invalid authoritative byte falls back safely instead of panicking.
    let invalid_byte = MzdStateShm {
        flags: MzdFlags::HAS_DISPLAY_POWER_MODE | MzdFlags::QUIESCING,
        power_phase: PowerPhase::Quiescing as u8,
        display_power_mode: 99,
        ..MzdStateShm::default()
    };
    assert_eq!(
        invalid_byte.display_power_mode(),
        DisplayPowerMode::Quiescing
    );
}

#[test]
fn evt_power_roundtrip_legacy_fallback_and_invalid_mode_rejection() {
    // Modern encoder sets POWER_FLAG_HAS_DISPLAY_MODE and preserves exact DisplayPowerMode.
    let frame = HalFrame::Event(HalEvent::Power {
        acc_on: false,
        ignition: IgnitionState::Start,
        battery_mv: Some(11_400),
        prewake_active: false,
        stealth_dark: false,
        quiescing: false,
        power_hold_active: false,
        battery_fresh: true,
        power_phase: PowerPhase::AccOffDebounce,
        display_power_mode: DisplayPowerMode::Awake,
    });
    let wire = frame.encode().expect("encode modern EvtPower");
    assert_ne!(wire[16 + 1] & POWER_FLAG_HAS_DISPLAY_MODE, 0);
    assert_eq!(wire[16 + 5], DisplayPowerMode::Awake as u8);
    assert_eq!(
        HalFrame::decode(&wire).expect("decode modern EvtPower"),
        frame
    );

    // Legacy 8-byte EvtPower without bit 6 (byte 5 == 0) derives StealthDark / Quiescing.
    let mut legacy = wire.clone();
    legacy[16 + 1] = 1 << 2; // stealth_dark, NO bit 6
    legacy[16 + 4] = PowerPhase::PreWake as u8;
    legacy[16 + 5] = 0;
    match HalFrame::decode(&legacy).expect("decode legacy prewake EvtPower") {
        HalFrame::Event(HalEvent::Power {
            display_power_mode,
            stealth_dark,
            power_phase,
            ..
        }) => {
            assert!(stealth_dark);
            assert_eq!(power_phase, PowerPhase::PreWake);
            assert_eq!(display_power_mode, DisplayPowerMode::StealthDark);
        }
        other => panic!("unexpected frame: {other:?}"),
    }

    // Invalid display_power_mode when bit 6 IS set fails closed.
    let mut bad = wire;
    bad[16 + 5] = 7;
    assert!(matches!(
        HalFrame::decode(&bad),
        Err(ProtocolError::InvalidField("power.display_power_mode"))
    ));
}

#[test]
fn veh_setting_desc_bounds_roundtrip_legacy_and_validation() {
    let mut hello = HalHello {
        board_id: "mazda3-gen1".to_owned(),
        display: [800, 480],
        has_backup_camera: true,
        has_carplay: false,
        has_tuner: true,
        has_aux: true,
        has_hud: true,
        hud_support: CapabilitySupport::Verified,
        hud_live_tx_enabled: false,
        bose_amp: true,
        max_volume: 63,
        region: VehicleRegion::NorthAmerica,
        boot1_bytes: 0,
        verified_eq_mask: 0,
        verified_bcm_mask: VehicleSettingKey::DoorLockMode.mask_bit()
            | VehicleSettingKey::HudBrightness.mask_bit(),
        audio_eq: Vec::new(),
        vehicle_settings: vec![
            VehicleSettingKey::DoorLockMode.verified_descriptor_with_bounds(true, 0, 2),
            VehicleSettingKey::HudBrightness.verified_descriptor(false),
            VehicleSettingDescriptor {
                key_id: VehicleSettingKey::Custom,
                key: "custom_flag".to_owned(),
                support: CapabilitySupport::Verified,
                value_kind: 0,
                live_tx: false,
                min_value: None,
                max_value: None,
            },
        ],
        guest_storage: GuestStorageInfo {
            path: "/var/lib/mzd/guest".to_owned(),
            backing: GuestStorageBacking::Memory,
            quota_bytes: 0,
        },
    };
    assert_eq!(
        hello.setting_bounds(VehicleSettingKey::DoorLockMode),
        Some((0, 2))
    );
    assert_eq!(
        hello.setting_max_value(VehicleSettingKey::DoorLockMode),
        Some(2)
    );
    assert_eq!(
        hello.setting_bounds(VehicleSettingKey::HudBrightness),
        Some((-20, 20))
    );

    let wire = HalFrame::Hello(Box::new(hello.clone()))
        .encode()
        .expect("encode Hello with bounds");
    let decoded = HalFrame::decode(&wire).expect("decode Hello with bounds");
    assert_eq!(decoded, HalFrame::Hello(Box::new(hello.clone())));

    // Legacy descriptor (flags=0, min/max=None) falls back to canonical default_bounds().
    let legacy_desc = VehicleSettingDescriptor {
        key_id: VehicleSettingKey::DoorLockMode,
        key: "door_lock_mode".to_owned(),
        support: CapabilitySupport::Verified,
        value_kind: 1,
        live_tx: true,
        min_value: None,
        max_value: None,
    };
    assert_eq!(legacy_desc.effective_bounds(), (0, 5));

    // Inverted bounds (min > max) fail closed on both encode and decode.
    hello.vehicle_settings[0].min_value = Some(5);
    hello.vehicle_settings[0].max_value = Some(2);
    assert!(matches!(
        HalFrame::Hello(Box::new(hello)).encode(),
        Err(ProtocolError::InvalidField("veh_setting.bounds"))
    ));

    let mut bad_wire = wire;
    // Flip a descriptor TLV header with HAS_BOUNDS so min=5 > max=2.
    let marker = b"door_lock_mode";
    let key_off = bad_wire
        .windows(marker.len())
        .position(|w| w == marker)
        .expect("find door_lock_mode TLV");
    let hdr_off = key_off - 8;
    assert_ne!(bad_wire[hdr_off + 3] & VEH_SETTING_DESC_FLAG_HAS_BOUNDS, 0);
    bad_wire[hdr_off + 6] = 5;
    bad_wire[hdr_off + 7] = 2;
    assert!(matches!(
        HalFrame::decode(&bad_wire),
        Err(ProtocolError::InvalidField("veh_setting.bounds"))
    ));
}

#[test]
fn bt_pairing_edge_events_gating_roundtrip_and_fail_closed() {
    let bonded = HalEvent::BtDeviceBonded {
        mac: "AA:BB:CC:DD:EE:FF".to_owned(),
        name: "Phone".to_owned(),
        connected: true,
        repaired: true,
    };
    assert_eq!(bonded.required_guest_cap(), GUEST_CAP_BT_PAIRING_EVENTS);
    let wire = HalFrame::Event(bonded.clone())
        .encode()
        .expect("encode BtDeviceBonded");
    assert_eq!(
        HalFrame::decode(&wire).expect("decode BtDeviceBonded"),
        HalFrame::Event(bonded)
    );

    // Empty MAC fails closed on encode and decode.
    let bad_bonded = HalEvent::BtDeviceBonded {
        mac: "   ".to_owned(),
        name: String::new(),
        connected: false,
        repaired: false,
    };
    assert!(matches!(
        HalFrame::Event(bad_bonded).encode(),
        Err(ProtocolError::InvalidField("bt_device_bonded.mac"))
    ));
    let mut empty_mac_frame = Vec::new();
    empty_mac_frame.extend_from_slice(
        &MzdHalHdr::new(
            HalOpcode::EvtBtDeviceBonded as u16,
            HalFlags::EVENT,
            0,
            0,
            4,
        )
        .to_le_bytes(),
    );
    empty_mac_frame.extend_from_slice(&[0u8; 4]);
    assert!(matches!(
        HalFrame::decode(&empty_mac_frame),
        Err(ProtocolError::InvalidField("bt_device_bonded.mac"))
    ));

    // Every BtPairingEndReason round-trips cleanly and requires GUEST_CAP_BT_PAIRING_EVENTS.
    for reason in [
        BtPairingEndReason::Bonded,
        BtPairingEndReason::Cancelled,
        BtPairingEndReason::TimedOut,
        BtPairingEndReason::Fault,
    ] {
        let ev = HalEvent::BtPairingEnded { reason };
        assert_eq!(ev.required_guest_cap(), GUEST_CAP_BT_PAIRING_EVENTS);
        let bytes = HalFrame::Event(ev.clone())
            .encode()
            .expect("encode BtPairingEnded");
        assert_eq!(
            HalFrame::decode(&bytes).expect("decode BtPairingEnded"),
            HalFrame::Event(ev)
        );
    }

    // Invalid pairing-end reason fails closed.
    let mut bad_end = Vec::new();
    bad_end.extend_from_slice(
        &MzdHalHdr::new(
            HalOpcode::EvtBtPairingEnded as u16,
            HalFlags::EVENT,
            0,
            0,
            4,
        )
        .to_le_bytes(),
    );
    bad_end.extend_from_slice(&[99u8, 0, 0, 0]);
    assert!(matches!(
        HalFrame::decode(&bad_end),
        Err(ProtocolError::InvalidField("bt_pairing_ended.reason"))
    ));

    // Extended telemetry vs baseline events keep distinct capability requirements.
    assert_eq!(
        HalEvent::VehicleClock(Default::default()).required_guest_cap(),
        GUEST_CAP_EXTENDED_TELEMETRY
    );
    assert_eq!(HalEvent::BtSspCleared.required_guest_cap(), 0);
}

#[test]
fn hud_brightness_normalization_monotonic_and_wire_exact() {
    assert_eq!(hud_brightness_pct_to_step(0), HUD_BRIGHTNESS_STEP_MIN);
    assert_eq!(hud_brightness_pct_to_step(50), 0);
    assert_eq!(hud_brightness_pct_to_step(100), HUD_BRIGHTNESS_STEP_MAX);
    assert_eq!(hud_brightness_pct_to_step(255), HUD_BRIGHTNESS_STEP_MAX);
    assert_eq!(hud_brightness_pct_to_step_checked(100), Some(20));
    assert_eq!(hud_brightness_pct_to_step_checked(101), None);

    let mut prev_step = HUD_BRIGHTNESS_STEP_MIN;
    for pct in 0u8..=100 {
        let step = hud_brightness_pct_to_step(pct);
        assert!((HUD_BRIGHTNESS_STEP_MIN..=HUD_BRIGHTNESS_STEP_MAX).contains(&step));
        assert!(step >= prev_step);
        prev_step = step;
    }

    let mut prev_pct = 0u8;
    for step in HUD_BRIGHTNESS_STEP_MIN..=HUD_BRIGHTNESS_STEP_MAX {
        let pct = hud_brightness_step_to_pct(step);
        assert!(pct <= 100);
        assert!(pct >= prev_pct);
        prev_pct = pct;
        let wire = hud_brightness_step_to_wire(step).expect("valid wire byte");
        assert!(wire <= HUD_BRIGHTNESS_WIRE_MAX);
        assert_eq!(hud_brightness_wire_to_step(wire), Some(step));
        // Every canonical step round-trips cleanly through percentage conversion.
        assert_eq!(hud_brightness_pct_to_step(pct), step);
    }
    assert_eq!(hud_brightness_step_to_wire(-21), None);
    assert_eq!(hud_brightness_step_to_wire(21), None);
    assert_eq!(hud_brightness_wire_to_step(41), None);
    assert_eq!(hud_brightness_step_to_pct(-99), 0);
    assert_eq!(hud_brightness_step_to_pct(99), 100);
}

#[test]
fn state_shm_flag_helpers_cover_muted_and_bose_amp() {
    let mut snap = StateSnapshot::default();
    assert!(!snap.is_muted());
    assert!(!snap.is_bose_amp());

    snap.flags |= MzdFlags::MUTED;
    assert!(snap.is_muted());
    assert!(!snap.is_bose_amp());

    snap.flags = MzdFlags::BOSE_AMP;
    assert!(!snap.is_muted());
    assert!(snap.is_bose_amp());

    snap.flags = MzdFlags::MUTED | MzdFlags::BOSE_AMP;
    assert!(snap.is_muted());
    assert!(snap.is_bose_amp());
}

#[test]
fn state_shm_audio_output_ready_authoritative_and_legacy_fallback() {
    // Authoritative flag set: bit 24 rules independently of display power mode.
    let mut shm = MzdStateShm {
        flags: MzdFlags::HAS_DISPLAY_POWER_MODE | MzdFlags::HAS_AUDIO_OUTPUT_READY,
        power_phase: PowerPhase::Running as u8,
        display_power_mode: DisplayPowerMode::Awake as u8,
        ..MzdStateShm::default()
    };
    assert!(shm.is_display_awake());
    assert!(!shm.is_audio_output_ready());

    shm.flags |= MzdFlags::AUDIO_OUTPUT_READY;
    assert!(shm.is_audio_output_ready());
    let words = shm.to_words();
    let rt = MzdStateShm::from_words(&words);
    assert!(rt.has_flag(MzdFlags::HAS_AUDIO_OUTPUT_READY));
    assert!(rt.has_flag(MzdFlags::AUDIO_OUTPUT_READY));
    assert!(rt.is_audio_output_ready());

    // Legacy daemon (bit 23 unset): falls back to is_display_awake().
    let legacy_awake = MzdStateShm {
        flags: MzdFlags::ACC_ON,
        power_phase: PowerPhase::Running as u8,
        ..MzdStateShm::default()
    };
    assert!(legacy_awake.is_audio_output_ready());

    let legacy_crank = MzdStateShm {
        flags: 0,
        power_phase: PowerPhase::AccOffDebounce as u8,
        ..MzdStateShm::default()
    };
    assert!(legacy_crank.is_audio_output_ready());

    let legacy_prewake = MzdStateShm {
        flags: MzdFlags::STEALTH_DARK | MzdFlags::PREWAKE_ACTIVE,
        power_phase: PowerPhase::PreWake as u8,
        ..MzdStateShm::default()
    };
    assert!(!legacy_prewake.is_audio_output_ready());

    let legacy_quiescing = MzdStateShm {
        flags: MzdFlags::QUIESCING,
        power_phase: PowerPhase::Quiescing as u8,
        ..MzdStateShm::default()
    };
    assert!(!legacy_quiescing.is_audio_output_ready());
}

#[test]
fn evt_audio_output_ready_roundtrip_legacy_fallback_and_sim_inject() {
    let make_audio = |ready: bool| {
        HalFrame::Event(HalEvent::Audio {
            active_stream: AudioStream::Media,
            latched_stream: AudioStream::Media,
            volume: 18,
            media_volume: 18,
            nav_volume: 14,
            call_volume: 20,
            max_volume: 63,
            muted: false,
            ducked: false,
            mic_enabled: false,
            bose_amp: true,
            audio_output_ready: ready,
            eq: Default::default(),
        })
    };

    let wire_ready = make_audio(true).encode().expect("encode ready EvtAudio");
    assert_eq!(
        wire_ready[MZD_HAL_HDR_SIZE + 7] & (AUDIO_FLAG_HAS_OUTPUT_READY | AUDIO_FLAG_OUTPUT_READY),
        AUDIO_FLAG_HAS_OUTPUT_READY | AUDIO_FLAG_OUTPUT_READY
    );
    assert_eq!(
        HalFrame::decode(&wire_ready).expect("decode ready EvtAudio"),
        make_audio(true)
    );

    let wire_unready = make_audio(false).encode().expect("encode unready EvtAudio");
    assert_eq!(
        wire_unready[MZD_HAL_HDR_SIZE + 7]
            & (AUDIO_FLAG_HAS_OUTPUT_READY | AUDIO_FLAG_OUTPUT_READY),
        AUDIO_FLAG_HAS_OUTPUT_READY
    );
    assert_eq!(
        HalFrame::decode(&wire_unready).expect("decode unready EvtAudio"),
        make_audio(false)
    );

    // Legacy daemon (bit 4 clear): defaults audio_output_ready to true.
    let mut legacy = wire_unready;
    legacy[MZD_HAL_HDR_SIZE + 7] &= !(AUDIO_FLAG_HAS_OUTPUT_READY | AUDIO_FLAG_OUTPUT_READY);
    assert_eq!(
        HalFrame::decode(&legacy).expect("decode legacy EvtAudio"),
        make_audio(true)
    );

    // SimInject::AudioOutputReady round-trips cleanly and rejects truncated payloads.
    for ready in [false, true] {
        let cmd = HalFrame::Command {
            id: 77,
            want_ack: true,
            cmd: HalCommand::SimInject(SimInject::AudioOutputReady { ready }),
        };
        let bytes = cmd.encode().expect("encode SimInject::AudioOutputReady");
        assert_eq!(bytes.len(), MZD_HAL_HDR_SIZE + 8);
        assert_eq!(
            HalFrame::decode(&bytes).expect("decode SimInject::AudioOutputReady"),
            cmd
        );
    }

    let mut trunc = Vec::new();
    trunc.extend_from_slice(
        &MzdHalHdr::new(
            HalOpcode::CmdSimInject as u16,
            HalFlags::CMD | HalFlags::WANT_ACK,
            0,
            78,
            4,
        )
        .to_le_bytes(),
    );
    trunc.extend_from_slice(&[28u8, 0, 0, 0]);
    assert!(matches!(
        HalFrame::decode(&trunc),
        Err(ProtocolError::Truncated)
    ));
}

#[test]
fn vehicle_setting_unknown_future_key_id_falls_back_to_custom_in_hello_and_event() {
    let make_hello = |settings: Vec<VehicleSettingDescriptor>| HalHello {
        board_id: "mazda-gen1".into(),
        display: [800, 480],
        has_backup_camera: true,
        has_carplay: true,
        has_tuner: true,
        has_aux: true,
        has_hud: false,
        hud_support: CapabilitySupport::Unsupported,
        hud_live_tx_enabled: false,
        bose_amp: true,
        max_volume: 63,
        region: VehicleRegion::NorthAmerica,
        boot1_bytes: 0,
        verified_eq_mask: 0,
        verified_bcm_mask: 0,
        audio_eq: Vec::new(),
        vehicle_settings: settings,
        guest_storage: GuestStorageInfo {
            path: "/var/lib/mzd/guest/default".into(),
            backing: GuestStorageBacking::Boot1,
            quota_bytes: 0,
        },
    };

    // 1. EvtHello with a future unknown raw_id (0x00FE) + non-empty TLV key string decodes
    //    cleanly as VehicleSettingKey::Custom preserving the string key.
    let mut future_desc = VehicleSettingKey::HudTilt.verified_descriptor(true);
    future_desc.key = "future_vehicle_setting_x".into();
    let base_hello = make_hello(vec![future_desc]);
    let mut hello_wire = HalFrame::Hello(Box::new(base_hello)).encode().unwrap();
    let key_bytes = b"future_vehicle_setting_x";
    let key_pos = hello_wire
        .windows(key_bytes.len())
        .position(|w| w == key_bytes)
        .expect("key string present in hello wire");
    let raw_id_pos = key_pos - 4;
    assert_eq!(
        u16::from_le_bytes([hello_wire[raw_id_pos], hello_wire[raw_id_pos + 1]]),
        VehicleSettingKey::HudTilt as u16
    );
    hello_wire[raw_id_pos..raw_id_pos + 2].copy_from_slice(&0x00FEu16.to_le_bytes());

    let decoded = HalFrame::decode(&hello_wire).expect("future raw_id + string key must decode");
    match decoded {
        HalFrame::Hello(h) => {
            assert_eq!(h.vehicle_settings.len(), 1);
            assert_eq!(h.vehicle_settings[0].key_id, VehicleSettingKey::Custom);
            assert_eq!(h.vehicle_settings[0].key, "future_vehicle_setting_x");
            assert_eq!(h.vehicle_settings[0].support, CapabilitySupport::Verified);
        }
        other => panic!("expected Hello, got {other:?}"),
    }

    // Unknown raw_id with EMPTY key string in EvtHello must still fail closed.
    let mut empty_hello = HalFrame::Hello(Box::new(make_hello(vec![VehicleSettingDescriptor {
        key_id: VehicleSettingKey::Custom,
        support: CapabilitySupport::Verified,
        value_kind: 0,
        live_tx: false,
        min_value: None,
        max_value: None,
        key: String::new(),
    }])))
    .encode()
    .unwrap();
    let n = empty_hello.len();
    empty_hello[n - 4..n - 2].copy_from_slice(&0x00FEu16.to_le_bytes());
    assert!(matches!(
        HalFrame::decode(&empty_hello),
        Err(ProtocolError::InvalidField("veh_setting.key_id"))
    ));

    // 2. EvtVehicleSetting (0x000F) with unknown future raw_id (0x00FD) + non-empty TLV key
    //    decodes cleanly as VehicleSettingKey::Custom; empty/missing key fails closed.
    let mut evt_wire = HalFrame::Event(HalEvent::VehicleSetting {
        key_id: VehicleSettingKey::HudTilt,
        key: "future_setting_y".into(),
        value: VehicleSettingValue::Int(7),
    })
    .encode()
    .unwrap();
    evt_wire[MZD_HAL_HDR_SIZE + 2..MZD_HAL_HDR_SIZE + 4].copy_from_slice(&0x00FDu16.to_le_bytes());
    assert_eq!(
        HalFrame::decode(&evt_wire).unwrap(),
        HalFrame::Event(HalEvent::VehicleSetting {
            key_id: VehicleSettingKey::Custom,
            key: "future_setting_y".into(),
            value: VehicleSettingValue::Int(7),
        })
    );

    let mut evt_no_key = vec![0u8; 8];
    evt_no_key[0] = 1;
    evt_no_key[2..4].copy_from_slice(&0x00FDu16.to_le_bytes());
    let evt_no_key_hdr = MzdHalHdr::new(
        HalOpcode::EvtVehicleSetting as u16,
        HalFlags::EVENT,
        0,
        0,
        evt_no_key.len() as u32,
    );
    assert!(matches!(
        HalFrame::decode_parts(evt_no_key_hdr, &evt_no_key),
        Err(ProtocolError::InvalidField("setting_key_id"))
    ));

    // 3. CmdSetVehicleSetting stays strict against unknown numeric raw_id.
    let mut cmd_wire = HalFrame::Command {
        id: 9,
        want_ack: true,
        cmd: HalCommand::SetVehicleSetting {
            key_id: VehicleSettingKey::HudTilt,
            key: "future_setting_y".into(),
            value: VehicleSettingValue::Int(7),
        },
    }
    .encode()
    .unwrap();
    cmd_wire[MZD_HAL_HDR_SIZE + 2..MZD_HAL_HDR_SIZE + 4].copy_from_slice(&0x00FDu16.to_le_bytes());
    assert!(matches!(
        HalFrame::decode(&cmd_wire),
        Err(ProtocolError::InvalidField("setting_key_id"))
    ));
}

#[test]
fn extended_safety_setting_keys_32_to_39_roundtrip_bounds_and_zero_legacy_mask() {
    let keys = [
        (
            VehicleSettingKey::SbsEnabled,
            32u16,
            "sbs_enabled",
            true,
            (0, 1),
        ),
        (
            VehicleSettingKey::SbsWarningDistance,
            33,
            "sbs_warning_distance",
            false,
            (0, 2),
        ),
        (
            VehicleSettingKey::DrssEnabled,
            34,
            "drss_enabled",
            true,
            (0, 1),
        ),
        (
            VehicleSettingKey::DrssWarningDistance,
            35,
            "drss_warning_distance",
            false,
            (0, 2),
        ),
        (
            VehicleSettingKey::SbsVolume,
            36,
            "sbs_volume",
            false,
            (0, 2),
        ),
        (
            VehicleSettingKey::ScbsEnabled,
            37,
            "scbs_enabled",
            true,
            (0, 1),
        ),
        (
            VehicleSettingKey::LdwsTiming,
            38,
            "ldws_timing",
            false,
            (0, 3),
        ),
        (
            VehicleSettingKey::LdwsWarningSensitivity,
            39,
            "ldws_warning_sensitivity",
            false,
            (0, 2),
        ),
    ];
    assert!(VehicleSettingKey::try_from(40).is_err());
    for (k, id, name, is_bool, bounds) in keys {
        assert_eq!(k as u16, id);
        assert_eq!(VehicleSettingKey::try_from(id), Ok(k));
        assert_eq!(k.as_str(), name);
        assert_eq!(VehicleSettingKey::from_key_str(name), k);
        assert_eq!(k.is_bool(), is_bool);
        assert!(k.requires_parked());
        assert_eq!(k.mask_bit(), 0);
        assert_eq!(k.default_bounds(), bounds);

        let desc = k.verified_descriptor(true);
        assert_eq!(desc.effective_bounds(), bounds);
        let val = if is_bool {
            VehicleSettingValue::Bool(true)
        } else {
            VehicleSettingValue::Int(bounds.1)
        };
        assert!(k.validate_value(val, None).is_ok());
        let ev = HalFrame::Event(HalEvent::VehicleSetting {
            key_id: k,
            key: name.to_owned(),
            value: val,
        });
        assert_eq!(HalFrame::decode(&ev.encode().unwrap()).unwrap(), ev);
        let cmd = HalFrame::Command {
            id: u32::from(id),
            want_ack: true,
            cmd: HalCommand::SetVehicleSetting {
                key_id: k,
                key: String::new(),
                value: val,
            },
        };
        let expected_cmd = HalFrame::Command {
            id: u32::from(id),
            want_ack: true,
            cmd: HalCommand::SetVehicleSetting {
                key_id: k,
                key: name.to_owned(),
                value: val,
            },
        };
        assert_eq!(
            HalFrame::decode(&cmd.encode().unwrap()).unwrap(),
            expected_cmd
        );
    }
}
