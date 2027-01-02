// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `mzd-protocol::hal` binary framing, wire codecs, merge rules, and sockets.

mod eco_maint;
mod extended;
mod roundtrip;

use super::codec_frame::finish_frame;
use super::*;
use crate::tlv::push_tlv_str;
use crate::MAX_HAL_PAYLOAD_BYTES;
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;

pub(super) fn roundtrip(frame: HalFrame) {
    let wire = frame.encode().expect("encode must succeed");
    assert!(wire.len() >= MZD_HAL_HDR_SIZE);
    let decoded = HalFrame::decode(&wire).expect("decode must succeed");
    assert_eq!(decoded, frame);
}

#[test]
fn roundtrip_hello_with_descriptors_and_unknown_tlv_skip() {
    let hello = HalHello {
        board_id: "mazda-gen1-cmu".into(),
        display: [800, 480],
        has_backup_camera: true,
        has_carplay: true,
        has_tuner: true,
        has_aux: true,
        has_hud: true,
        hud_support: CapabilitySupport::OptInExperimental,
        hud_live_tx_enabled: false,
        bose_amp: true,
        max_volume: 63,
        region: VehicleRegion::NorthAmerica,
        boot1_bytes: 16_777_216,
        verified_eq_mask: AudioEqParam::Bass.mask_bit() | AudioEqParam::Treble.mask_bit(),
        verified_bcm_mask: VehicleSettingKey::WalkAwayLock.mask_bit(),
        audio_eq: vec![
            AudioEqDescriptor {
                param: AudioEqParam::Bass,
                support: CapabilitySupport::Verified,
                min: -6,
                max: 6,
                default: 0,
                live_tx: true,
            },
            AudioEqDescriptor {
                param: AudioEqParam::Audiopilot,
                support: CapabilitySupport::OptInExperimental,
                min: 0,
                max: 1,
                default: 0,
                live_tx: false,
            },
        ],
        vehicle_settings: vec![VehicleSettingDescriptor {
            key_id: VehicleSettingKey::WalkAwayLock,
            key: "walk_away_lock".into(),
            support: CapabilitySupport::OptInExperimental,
            value_kind: 0,
            live_tx: false,
            min_value: Some(0),
            max_value: Some(1),
        }],
        guest_storage: GuestStorageInfo {
            path: "/var/lib/mzd/guest/app".into(),
            backing: GuestStorageBacking::Boot1,
            quota_bytes: 16_777_216,
        },
    };

    let frame = HalFrame::Hello(Box::new(hello.clone()));
    let mut wire = frame.encode().unwrap();

    // Append an unknown additive v1 TLV tag and bump payload_len -> must skip cleanly!
    let mut extra = Vec::new();
    push_tlv_str(&mut extra, 0x0999, "future-v1-field").unwrap();
    let new_plen = (wire.len() - MZD_HAL_HDR_SIZE + extra.len()) as u32;
    wire[12..16].copy_from_slice(&new_plen.to_le_bytes());
    wire.extend_from_slice(&extra);

    let decoded = HalFrame::decode(&wire).unwrap();
    assert_eq!(decoded, HalFrame::Hello(Box::new(hello)));
}

#[test]
fn gnss_fix_codec_fails_closed_on_bad_checksum_overflow_and_bounds() {
    let mut bad_csum = GnssFixObservation::default();
    bad_csum.nmea_sentences.push(
        "$GPRMC,182957.000,A,3414.41764,N,07752.90102,W,12.50,180.25,100426,,,A*00".to_owned(),
    );
    assert!(matches!(
        HalFrame::Event(HalEvent::GnssFix(bad_csum)).encode(),
        Err(ProtocolError::InvalidField("gnss.nmea_sentence"))
    ));

    let mut proprietary = GnssFixObservation::default();
    proprietary
        .nmea_sentences
        .push("$PSTMCPU,100,-1,98*4E".to_owned());
    assert!(matches!(
        HalFrame::Event(HalEvent::GnssFix(proprietary)).encode(),
        Err(ProtocolError::InvalidField("gnss.nmea_sentence"))
    ));

    let mut too_many = GnssFixObservation::default();
    for _ in 0..5 {
        too_many.nmea_sentences.push("$GPHDT,180.2,T*3E".to_owned());
    }
    assert!(matches!(
        HalFrame::Event(HalEvent::GnssFix(too_many)).encode(),
        Err(ProtocolError::InvalidField("gnss.nmea_sentences"))
    ));

    let bad_lat = GnssFixObservation {
        lat_e7: Some(900_000_001),
        lon_e7: Some(0),
        ..GnssFixObservation::default()
    };
    assert!(matches!(
        HalFrame::Event(HalEvent::GnssFix(bad_lat)).encode(),
        Err(ProtocolError::InvalidField("gnss.lat_e7"))
    ));

    let bad_hdg = GnssFixObservation {
        heading_mdeg: Some(360_001),
        ..GnssFixObservation::default()
    };
    assert!(matches!(
        HalFrame::Event(HalEvent::GnssFix(bad_hdg)).encode(),
        Err(ProtocolError::InvalidField("gnss.heading_mdeg"))
    ));
}

#[test]
fn fail_closed_on_bad_magic_oversized_truncated_and_unknown_opcode() {
    // Bad magic/version (0x4D02 instead of 0x4D01)
    let bad_magic = MzdHalHdr {
        magic_ver: 0x4D02,
        op: HalOpcode::CmdGuestReady as u16,
        flags: HalFlags::CMD,
        status: 0,
        id: 1,
        payload_len: 0,
    }
    .to_le_bytes();
    assert!(matches!(
        HalFrame::decode(&bad_magic),
        Err(ProtocolError::BadMagic {
            expected: 0x4D01,
            actual: 0x4D02
        })
    ));

    // Oversized payload_len (> 16 KiB)
    let huge = MzdHalHdr::new(
        HalOpcode::CmdGuestReady as u16,
        HalFlags::CMD,
        0,
        1,
        (MAX_HAL_PAYLOAD_BYTES + 4) as u32,
    )
    .to_le_bytes();
    assert!(matches!(
        HalFrame::decode(&huge),
        Err(ProtocolError::PayloadTooLarge { .. })
    ));

    // Truncated header
    assert!(matches!(
        HalFrame::decode(&[0x01, 0x4D, 0x00]),
        Err(ProtocolError::Truncated)
    ));

    // Unknown opcode
    let unknown_op = MzdHalHdr::new(0x0999, HalFlags::CMD, 0, 1, 0).to_le_bytes();
    assert!(matches!(
        HalFrame::decode(&unknown_op),
        Err(ProtocolError::UnknownOpcode(0x0999))
    ));
}

#[test]
fn hal_server_and_client_binary_socket_roundtrip() {
    let dir = std::env::temp_dir().join(format!("mzd-hal-bin-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let sock_path = dir.join("hal.sock");

    let srv = HalServer::bind(&sock_path).unwrap();
    let mut cli = HalClient::connect(&sock_path).unwrap();
    cli.set_nonblocking(true).unwrap();

    let mut peer = srv.accept_nonblocking().unwrap().expect("accepted client");
    assert_eq!(peer.peer_pid(), Some(std::process::id() as libc::pid_t));

    let ev = HalEvent::Display {
        backlight_pct: 70,
        scrim_alpha: 0,
        night_mode: true,
        screen_off: false,
        drm_failover: false,
        reverse_override: false,
        last_wake: Some("manual".into()),
    };
    peer.send_event(ev.clone()).unwrap();
    assert_eq!(cli.try_recv().unwrap(), Some(HalFrame::Event(ev)));

    cli.send_cmd(7, true, HalCommand::ClaimDrmMaster).unwrap();
    let rx = peer.try_recv().unwrap().expect("received cmd");
    assert_eq!(
        rx,
        HalFrame::Command {
            id: 7,
            want_ack: true,
            cmd: HalCommand::ClaimDrmMaster,
        }
    );

    let ack = HalAck {
        status: AckStatus::Ok,
        detail: "drm master released".into(),
        persisted: false,
    };
    peer.send_ack(7, ack.clone()).unwrap();
    assert_eq!(cli.try_recv().unwrap(), Some(HalFrame::Ack { id: 7, ack }));
    assert_eq!(cli.try_recv().unwrap(), None);

    // Back-to-back pipelined frames must deframe cleanly without losing bytes.
    let ev1 = HalEvent::Reverse {
        engaged: true,
        source: ReverseSource::Gpio,
    };
    let ev2 = HalEvent::DoorUnlockWake;
    let ev3 = HalEvent::ShutdownRequested {
        reason: ShutdownReason::AccOff,
        deadline_ms: 250,
    };
    peer.send_event(ev1.clone()).unwrap();
    peer.send_event(ev2.clone()).unwrap();
    peer.send_event(ev3.clone()).unwrap();
    assert_eq!(cli.try_recv().unwrap(), Some(HalFrame::Event(ev1)));
    assert_eq!(cli.try_recv().unwrap(), Some(HalFrame::Event(ev2)));
    assert_eq!(cli.try_recv().unwrap(), Some(HalFrame::Event(ev3)));
    assert_eq!(cli.try_recv().unwrap(), None);

    drop(cli);
    drop(peer);
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn guest_ready_rejects_truncated_payload_and_typed_vehicle_setting_works_without_tlv() {
    // Canonical v1 CmdGuestReady strictly requires 4-byte { caps: u32 }; 0-byte or short
    // payloads MUST be rejected fail-closed!
    let empty_ready = MzdHalHdr::new(
        HalOpcode::CmdGuestReady as u16,
        HalFlags::CMD | HalFlags::WANT_ACK,
        0,
        55,
        0,
    )
    .to_le_bytes();
    assert!(matches!(
        HalFrame::decode(&empty_ready),
        Err(ProtocolError::Truncated)
    ));

    let mut short_ready = Vec::new();
    short_ready.extend_from_slice(
        &MzdHalHdr::new(
            HalOpcode::CmdGuestReady as u16,
            HalFlags::CMD | HalFlags::WANT_ACK,
            0,
            55,
            2,
        )
        .to_le_bytes(),
    );
    short_ready.extend_from_slice(&[0u8; 2]);
    assert!(matches!(
        HalFrame::decode(&short_ready),
        Err(ProtocolError::Truncated)
    ));

    // Canonical 4-byte CmdGuestReady { caps } round-trips cleanly.
    for caps in [
        0u32,
        GUEST_CAP_REVERSE_RENDER,
        GUEST_CAP_BOOT_UI,
        GUEST_CAP_REVERSE_RENDER | GUEST_CAP_BOOT_UI,
    ] {
        let encoded = HalFrame::Command {
            id: 55,
            want_ack: true,
            cmd: HalCommand::GuestReady { caps },
        }
        .encode()
        .unwrap();
        assert_eq!(encoded.len(), MZD_HAL_HDR_SIZE + 4);
        assert_eq!(
            HalFrame::decode(&encoded).unwrap(),
            HalFrame::Command {
                id: 55,
                want_ack: true,
                cmd: HalCommand::GuestReady { caps },
            }
        );
    }

    // Zero-TLV pure 8-byte typed VehicleSettingKey payload resolves canonical name cleanly
    let mut wire = Vec::new();
    let hdr = MzdHalHdr::new(
        HalOpcode::CmdSetVehicleSetting as u16,
        HalFlags::CMD | HalFlags::WANT_ACK,
        0,
        56,
        8,
    );
    wire.extend_from_slice(&hdr.to_le_bytes());
    wire.extend_from_slice(&[0, 0, (VehicleSettingKey::WalkAwayLock as u16) as u8, 0]);
    wire.extend_from_slice(&1i32.to_le_bytes());
    assert_eq!(
        HalFrame::decode(&wire).unwrap(),
        HalFrame::Command {
            id: 56,
            want_ack: true,
            cmd: HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::WalkAwayLock,
                key: "walk_away_lock".into(),
                value: VehicleSettingValue::Bool(true),
            },
        }
    );
}

#[test]
fn canonical_eq_bounds_and_support() {
    for (param, bounds) in [
        (AudioEqParam::Bass, (-6, 6)),
        (AudioEqParam::Treble, (-6, 6)),
        (AudioEqParam::Fade, (-8, 8)),
        (AudioEqParam::Balance, (-8, 8)),
        (AudioEqParam::SpeedVolume, (0, 7)),
        (AudioEqParam::Centerpoint, (0, 1)),
        (AudioEqParam::Audiopilot, (0, 1)),
    ] {
        assert_eq!(param.bounds(), bounds);
    }

    assert!(AudioEqParam::Fade.is_valid(-8));
    assert!(AudioEqParam::Fade.is_valid(8));
    assert!(!AudioEqParam::Fade.is_valid(9));
    assert_eq!(AudioEqParam::SpeedVolume.clamp(12), 7);
    assert!(AudioEqParam::SpeedVolume.is_non_bose_only());
    assert!(!AudioEqParam::Bass.is_non_bose_only());
    assert!(!AudioEqParam::SpeedVolume.is_supported_on(true));
    assert!(AudioEqParam::SpeedVolume.is_supported_on(false));
    assert!(AudioEqParam::Centerpoint.is_supported_on(true));
    assert!(!AudioEqParam::Centerpoint.is_supported_on(false));
    assert_eq!(AudioEqParam::verified_mask(true), 0x6F);
    assert_eq!(AudioEqParam::verified_mask(false), 0x1F);
}

#[test]
fn canonical_eq_descriptors_bose_and_std() {
    let bose_descs = AudioEqParam::canonical_descriptors(true, true);
    assert_eq!(bose_descs.len(), 7);
    for d in &bose_descs {
        let supported = d.param != AudioEqParam::SpeedVolume;
        assert_eq!(
            d.support,
            if supported {
                CapabilitySupport::Verified
            } else {
                CapabilitySupport::Unsupported
            }
        );
        assert_eq!(d.live_tx, supported);
    }
    let std_descs = AudioEqParam::canonical_descriptors(false, true);
    assert_eq!(std_descs[4].support, CapabilitySupport::Verified);
    assert!(std_descs[4].live_tx);
    assert_eq!(std_descs[5].support, CapabilitySupport::Unsupported);
    assert!(!std_descs[5].live_tx);
    assert_eq!(std_descs[6].support, CapabilitySupport::Unsupported);
    assert!(!std_descs[6].live_tx);
}

#[test]
fn radio_grids_brightness_power_phase_and_usb_update_decode() {
    assert!(RadioBand::Fm.is_valid_frequency(VehicleRegion::NorthAmerica, 89_900));
    assert!(!RadioBand::Fm.is_valid_frequency(VehicleRegion::NorthAmerica, 89_800));
    assert!(RadioBand::Fm.is_valid_frequency(VehicleRegion::Europe, 89_800));
    assert!(RadioBand::Fm.is_valid_frequency(VehicleRegion::Japan, 76_000));
    assert_eq!(
        RadioBand::Fm.step_frequency(VehicleRegion::NorthAmerica, 107_900, true),
        87_700
    );
    assert_eq!(
        RadioBand::Am.step_frequency(VehicleRegion::NorthAmerica, 530, false),
        1_710
    );

    assert_eq!(crate::brightness_step_to_percent(-5), 0);
    assert_eq!(crate::brightness_step_to_percent(0), 50);
    assert_eq!(crate::brightness_step_to_percent(5), 100);
    assert_eq!(PowerPhase::try_from(0), Ok(PowerPhase::Running));
    assert_eq!(PowerPhase::try_from(5), Ok(PowerPhase::PoweringDown));
    assert!(PowerPhase::try_from(6).is_err());

    // Legacy 0-byte CmdUsbUpdate decodes as Install; invalid mode/len fails closed.
    let legacy_usb = MzdHalHdr::new(
        HalOpcode::CmdUsbUpdate as u16,
        HalFlags::CMD | HalFlags::WANT_ACK,
        0,
        99,
        0,
    )
    .to_le_bytes();
    assert_eq!(
        HalFrame::decode(&legacy_usb).unwrap(),
        HalFrame::Command {
            id: 99,
            want_ack: true,
            cmd: HalCommand::UsbUpdate {
                mode: UsbUpdateMode::Install,
            },
        }
    );

    let mut staged_mode = Vec::new();
    staged_mode.extend_from_slice(
        &MzdHalHdr::new(
            HalOpcode::CmdUsbUpdate as u16,
            HalFlags::CMD | HalFlags::WANT_ACK,
            0,
            98,
            1,
        )
        .to_le_bytes(),
    );
    staged_mode.push(2);
    assert_eq!(
        HalFrame::decode(&staged_mode).unwrap(),
        HalFrame::Command {
            id: 98,
            want_ack: true,
            cmd: HalCommand::UsbUpdate {
                mode: UsbUpdateMode::ApplyStaged,
            },
        }
    );

    let mut bad_mode = Vec::new();
    bad_mode.extend_from_slice(
        &MzdHalHdr::new(HalOpcode::CmdUsbUpdate as u16, HalFlags::CMD, 0, 100, 1).to_le_bytes(),
    );
    bad_mode.push(3);
    assert!(matches!(
        HalFrame::decode(&bad_mode),
        Err(ProtocolError::InvalidField("usb_update.mode"))
    ));

    let mut bad_len = Vec::new();
    bad_len.extend_from_slice(
        &MzdHalHdr::new(HalOpcode::CmdUsbUpdate as u16, HalFlags::CMD, 0, 101, 2).to_le_bytes(),
    );
    bad_len.extend_from_slice(&[0, 0]);
    assert!(matches!(
        HalFrame::decode(&bad_len),
        Err(ProtocolError::InvalidField("usb_update.len"))
    ));
}

#[test]
fn evt_bluetooth_bt_ready_flag_roundtrip_and_legacy_backcompat() {
    // Legacy wire payload with bit 2 unset (`flags = 0x03`) MUST decode `bt_ready = false`.
    let mut legacy_payload = Vec::new();
    legacy_payload.extend_from_slice(&120u16.to_le_bytes());
    legacy_payload.push(BT_FLAG_DISCOVERABLE | BT_FLAG_PAIRABLE);
    legacy_payload.push(0);
    legacy_payload.extend_from_slice(&[0; 4]);
    push_tlv_str(&mut legacy_payload, tlv_tags::BT_ADAPTER_NAME, "Mazda").unwrap();
    let legacy_frame = finish_frame(
        HalOpcode::EvtBluetooth,
        HalFlags::EVENT,
        0,
        0,
        &legacy_payload,
    )
    .unwrap();
    assert_eq!(
        HalFrame::decode(&legacy_frame).unwrap(),
        HalFrame::Event(HalEvent::Bluetooth {
            adapter_name: "Mazda".into(),
            discoverable: true,
            remaining_s: 120,
            pairable: true,
            bt_ready: false,
            devices: Vec::new(),
            fault: None,
        })
    );

    // Ready-only (`flags = BT_FLAG_READY = 1 << 2`) roundtrips cleanly without discoverable/pairable.
    let ready_only = HalFrame::Event(HalEvent::Bluetooth {
        adapter_name: "Mazda Connect".into(),
        discoverable: false,
        remaining_s: 0,
        pairable: false,
        bt_ready: true,
        devices: Vec::new(),
        fault: None,
    });
    let encoded = ready_only.encode().unwrap();
    assert_eq!(encoded[MZD_HAL_HDR_SIZE + 2], BT_FLAG_READY);
    assert_eq!(HalFrame::decode(&encoded).unwrap(), ready_only);
}

#[test]
fn cmd_set_media_source_wire_layout_and_unknown_source() {
    for (source, byte) in [
        (MediaSource::Guest, 0u8),
        (MediaSource::Tuner, 1u8),
        (MediaSource::Disc, 2u8),
        (MediaSource::Aux, 3u8),
    ] {
        let cmd = HalCommand::SetMediaSource { source };
        let raw = HalFrame::Command {
            id: 9,
            want_ack: true,
            cmd,
        }
        .encode()
        .unwrap();
        assert_eq!(raw[2..4], 0x0106u16.to_le_bytes());
        assert_eq!(raw[MZD_HAL_HDR_SIZE..], [byte, 0, 0, 0]);

        // Reserved bytes are ignored; a source this build does not know is an error, never
        // a silent fallback to another source.
        let mut wire = raw.clone();
        wire[MZD_HAL_HDR_SIZE + 1..].copy_from_slice(&[0xAA, 0xBB, 0xCC]);
        assert_eq!(
            HalFrame::decode(&wire).unwrap(),
            HalFrame::decode(&raw).unwrap()
        );
        wire[MZD_HAL_HDR_SIZE] = 4;
        assert!(matches!(
            HalFrame::decode(&wire),
            Err(ProtocolError::InvalidField("media_source"))
        ));
    }
}

#[test]
fn cmd_set_backlight_scale_roundtrip_clamping_and_reserved_ignored() {
    // Out-of-range inputs clamp cleanly on encode; reserved byte is ignored on RX.
    let raw_over = HalFrame::Command {
        id: 77,
        want_ack: true,
        cmd: HalCommand::SetBacklightScale {
            scale_pct: 250,
            ramp_ms: 9_999,
        },
    }
    .encode()
    .unwrap();
    assert_eq!(raw_over.len(), MZD_HAL_HDR_SIZE + 4);
    assert_eq!(raw_over[MZD_HAL_HDR_SIZE], 100);
    assert_eq!(raw_over[MZD_HAL_HDR_SIZE + 1], 0);
    assert_eq!(
        u16::from_le_bytes([
            raw_over[MZD_HAL_HDR_SIZE + 2],
            raw_over[MZD_HAL_HDR_SIZE + 3]
        ]),
        BACKLIGHT_SCALE_MAX_RAMP_MS
    );
    assert_eq!(
        HalFrame::decode(&raw_over).unwrap(),
        HalFrame::Command {
            id: 77,
            want_ack: true,
            cmd: HalCommand::SetBacklightScale {
                scale_pct: 100,
                ramp_ms: BACKLIGHT_SCALE_MAX_RAMP_MS,
            },
        }
    );

    // Non-zero reserved byte + unclamped wire values from a peer clamp cleanly on decode.
    let mut wire = Vec::new();
    wire.extend_from_slice(
        &MzdHalHdr::new(
            HalOpcode::CmdSetBacklightScale as u16,
            HalFlags::CMD | HalFlags::WANT_ACK,
            0,
            78,
            4,
        )
        .to_le_bytes(),
    );
    wire.extend_from_slice(&[180, 0xAB, 0x88, 0x13]); // scale=180->100, rsv=0xAB ignored, ramp=5000->3000
    assert_eq!(
        HalFrame::decode(&wire).unwrap(),
        HalFrame::Command {
            id: 78,
            want_ack: true,
            cmd: HalCommand::SetBacklightScale {
                scale_pct: 100,
                ramp_ms: 3_000,
            },
        }
    );

    // Truncated payload fails closed.
    let mut short = Vec::new();
    short.extend_from_slice(
        &MzdHalHdr::new(
            HalOpcode::CmdSetBacklightScale as u16,
            HalFlags::CMD,
            0,
            79,
            2,
        )
        .to_le_bytes(),
    );
    short.extend_from_slice(&[28, 0]);
    assert!(matches!(
        HalFrame::decode(&short),
        Err(ProtocolError::Truncated)
    ));
}

#[test]
fn hello_eq_and_setting_liveness_helpers_respect_descriptors_and_mask_fallback() {
    let mut hello = HalHello {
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
        boot1_bytes: 2 * 1024 * 1024,
        verified_eq_mask: AudioEqParam::verified_mask(true),
        verified_bcm_mask: VehicleSettingKey::WalkAwayLock.mask_bit()
            | VehicleSettingKey::RainSensingWipers.mask_bit(),
        audio_eq: Vec::new(),
        vehicle_settings: Vec::new(),
        guest_storage: GuestStorageInfo {
            path: "/var/lib/mzd/guest/test".into(),
            backing: GuestStorageBacking::Memory,
            quota_bytes: 1024,
        },
    };

    // Empty descriptor lists fall back to masks (`Custom` is always false).
    assert!(hello.eq_descriptor(AudioEqParam::Bass).is_none());
    assert!(hello.is_eq_live(AudioEqParam::Bass));
    assert!(hello.is_eq_live(AudioEqParam::Audiopilot));
    assert!(!hello.is_eq_live(AudioEqParam::SpeedVolume));
    assert!(hello
        .setting_descriptor(VehicleSettingKey::Custom)
        .is_none());
    assert!(!hello.is_setting_live(VehicleSettingKey::Custom));
    assert!(hello.is_setting_live(VehicleSettingKey::WalkAwayLock));
    assert!(!hello.is_setting_live(VehicleSettingKey::HudHeight));

    // Populated descriptors take strict precedence over raw masks (`live_tx` required!).
    hello.audio_eq = AudioEqParam::canonical_descriptors(true, true);
    hello.audio_eq[0].live_tx = false; // Bass policy-disabled even though bit set in mask.
    assert_eq!(
        hello.eq_descriptor(AudioEqParam::Bass).unwrap().param,
        AudioEqParam::Bass
    );
    assert!(!hello.is_eq_live(AudioEqParam::Bass));
    assert!(hello.is_eq_live(AudioEqParam::Treble));
    assert!(!hello.is_eq_live(AudioEqParam::SpeedVolume));

    hello.vehicle_settings = vec![
        VehicleSettingKey::WalkAwayLock.verified_descriptor(true),
        VehicleSettingKey::RainSensingWipers.verified_descriptor(false),
        VehicleSettingDescriptor {
            key_id: VehicleSettingKey::Custom,
            key: "custom_key".into(),
            support: CapabilitySupport::Verified,
            value_kind: 0,
            live_tx: true,
            min_value: None,
            max_value: None,
        },
    ];
    assert_eq!(
        hello
            .setting_descriptor(VehicleSettingKey::WalkAwayLock)
            .unwrap()
            .key_id,
        VehicleSettingKey::WalkAwayLock
    );
    assert!(hello.is_setting_live(VehicleSettingKey::WalkAwayLock));
    assert!(!hello.is_setting_live(VehicleSettingKey::RainSensingWipers));
    assert!(!hello.is_setting_live(VehicleSettingKey::HudHeight));
    assert!(hello
        .setting_descriptor(VehicleSettingKey::Custom)
        .is_none());
    assert!(!hello.is_setting_live(VehicleSettingKey::Custom));
}

#[test]
fn vehicle_setting_discrete_values_and_step_value_always_validate() {
    assert_eq!(
        VehicleSettingKey::InteriorLightTimeoutSec.discrete_values(),
        Some(&[7, 15, 30, 60][..])
    );
    assert_eq!(
        VehicleSettingKey::AutoRelockTimeSec.discrete_values(),
        Some(&[30, 60, 90][..])
    );
    assert_eq!(
        VehicleSettingKey::InteriorLightDoorOpenMin.discrete_values(),
        Some(&[10, 30, 60][..])
    );
    assert_eq!(
        VehicleSettingKey::HeadlightOffTimerSec.discrete_values(),
        Some(&[0, 30, 60, 90, 120][..])
    );
    assert_eq!(
        VehicleSettingKey::ComingHomeLightSec.discrete_values(),
        Some(&[0, 30, 60, 90, 120][..])
    );
    assert_eq!(VehicleSettingKey::HudHeight.discrete_values(), None);
    assert_eq!(VehicleSettingKey::WalkAwayLock.discrete_values(), None);

    // Discrete step + clamp + off-grid snap.
    assert_eq!(
        VehicleSettingKey::InteriorLightTimeoutSec.step_value(VehicleSettingValue::Int(7), 1, None),
        VehicleSettingValue::Int(15)
    );
    assert_eq!(
        VehicleSettingKey::InteriorLightTimeoutSec.step_value(
            VehicleSettingValue::Int(15),
            -5,
            None
        ),
        VehicleSettingValue::Int(7)
    );
    assert_eq!(
        VehicleSettingKey::InteriorLightTimeoutSec.step_value(
            VehicleSettingValue::Int(30),
            10,
            None
        ),
        VehicleSettingValue::Int(60)
    );
    // Off-grid 20 snaps to nearest (15), then +1 -> 30.
    assert_eq!(
        VehicleSettingKey::InteriorLightTimeoutSec.step_value(
            VehicleSettingValue::Int(20),
            1,
            None
        ),
        VehicleSettingValue::Int(30)
    );

    // DoorLockMode honors dynamic door_lock_max (MT=2, AT5=4, AT6=5).
    assert_eq!(
        VehicleSettingKey::DoorLockMode.step_value(VehicleSettingValue::Int(2), 1, Some(2)),
        VehicleSettingValue::Int(2)
    );
    assert_eq!(
        VehicleSettingKey::DoorLockMode.step_value(VehicleSettingValue::Int(4), 1, None),
        VehicleSettingValue::Int(5)
    );

    // Exhaustive check across all 31 typed keys & extreme deltas (incl. i32::MIN / i32::MAX).
    for id in 1u16..=31 {
        let key = VehicleSettingKey::try_from(id).unwrap();
        for door_max in [None, Some(2), Some(4), Some(5)] {
            let starts = [
                VehicleSettingValue::Bool(false),
                VehicleSettingValue::Bool(true),
                VehicleSettingValue::Int(-999),
                VehicleSettingValue::Int(0),
                VehicleSettingValue::Int(17),
                VehicleSettingValue::Int(999),
            ];
            for cur in starts {
                for delta in [i32::MIN, -100, -1, 0, 1, 100, i32::MAX] {
                    let next = key.step_value(cur, delta, door_max);
                    assert!(
                        key.validate_value(next, door_max).is_ok(),
                        "step_value({key:?}, {cur:?}, {delta}, {door_max:?}) = {next:?} failed validation"
                    );
                }
            }
        }
    }
}

#[test]
fn overlong_hal_socket_path_reports_limit_and_hint() {
    let long_path = PathBuf::from(format!("/tmp/{}/hal.sock", "b".repeat(120)));
    let err = HalClient::connect(&long_path).err().expect("must fail");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    let msg = err.to_string();
    assert!(msg.contains("sun_path limit"), "got: {msg}");
    assert!(msg.contains("--run-dir /tmp/mzd-vm"), "got: {msg}");
    assert!(msg.contains(&long_path.display().to_string()), "got: {msg}");
}

#[test]
fn hal_client_implements_as_raw_fd_and_new_sim_inject_roundtrips() {
    let dir = std::env::temp_dir().join(format!("mzd-hal-asrawfd-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let sock_path = dir.join("hal.sock");
    let srv = HalServer::bind(&sock_path).unwrap();
    let cli = HalClient::connect(&sock_path).unwrap();
    assert_eq!(cli.as_raw_fd(), cli.raw_fd());
    drop(cli);
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);

    let frames = [
        HalFrame::Command {
            id: 1,
            want_ack: true,
            cmd: HalCommand::SimInject(SimInject::Maintenance(MaintenanceEvent {
                valid_mask: MAINT_VALID_OIL_DTR_PCT | MAINT_VALID_MAINT_WRENCH,
                oil_deterioration_pct: 40,
                maint_wrench_active: 1,
                ..MaintenanceEvent::default()
            })),
        },
        HalFrame::Command {
            id: 2,
            want_ack: true,
            cmd: HalCommand::SimInject(SimInject::BtSsp {
                address: "11:22:33:44:55:66".to_owned(),
                name: "Roadster".to_owned(),
                passkey: 654_321,
                clear: false,
            }),
        },
        HalFrame::Command {
            id: 3,
            want_ack: true,
            cmd: HalCommand::SimInject(SimInject::BtSsp {
                address: String::new(),
                name: String::new(),
                passkey: 0,
                clear: true,
            }),
        },
        HalFrame::Command {
            id: 4,
            want_ack: true,
            cmd: HalCommand::SimInject(SimInject::BtDevices(vec![
                BluetoothDevice {
                    address: "11:22:33:44:55:66".to_owned(),
                    name: "Roadster".to_owned(),
                    connected: true,
                    connecting: false,
                },
                BluetoothDevice {
                    address: "AA:BB:CC:DD:EE:FF".to_owned(),
                    name: "Backup".to_owned(),
                    connected: false,
                    connecting: true,
                },
            ])),
        },
        HalFrame::Command {
            id: 5,
            want_ack: true,
            cmd: HalCommand::SimInject(SimInject::BtDevices(Vec::new())),
        },
    ];
    for f in frames {
        let raw = f.encode().unwrap();
        let dec = HalFrame::decode(&raw).unwrap();
        assert_eq!(dec, f);
    }
}
