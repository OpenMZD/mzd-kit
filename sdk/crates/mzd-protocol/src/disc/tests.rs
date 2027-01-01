// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::hal::{HalCommand, HalEvent, HalFrame, SimInject, GUEST_CAP_DISC};
use crate::hal::{GUEST_CAP_EXTENDED_TELEMETRY, MZD_HAL_HDR_SIZE};

fn body(frame: &HalFrame) -> Vec<u8> {
    let raw = frame.encode().unwrap();
    assert_eq!(&HalFrame::decode(&raw).unwrap(), frame);
    raw[MZD_HAL_HDR_SIZE..].to_vec()
}

/// `frame` with its payload replaced by `payload`.
fn with_body(frame: &HalFrame, payload: &[u8]) -> Vec<u8> {
    let mut raw = frame.encode().unwrap();
    raw.truncate(MZD_HAL_HDR_SIZE);
    raw[12..16].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    raw.extend_from_slice(payload);
    raw
}

#[test]
fn state_layout_and_unknown_values() {
    let frame = HalFrame::Event(HalEvent::Disc(DiscState {
        drive: DiscDrive::Ready,
        fault: DiscFault::None,
        kind: DiscKind::Data,
        playback: DiscPlayback::Rewind,
        repeat: DiscRepeat::Track,
        shuffle: DiscShuffle::Folder,
        track: 0x0102,
        tracks: 0x0304,
        folder: Some(0),
        elapsed_s: 0x0506_0708,
    }));
    let wire = [3, 0, 2, 4, 1, 1, 2, 1, 4, 3, 0, 0, 8, 7, 6, 5];
    assert_eq!(body(&frame), wire);

    // A value this build does not know is an error, never a silent default.
    for field in 0..6 {
        let mut bad = wire;
        bad[field] = 9;
        assert!(matches!(
            HalFrame::decode(&with_body(&frame, &bad)),
            Err(ProtocolError::InvalidField(_))
        ));
    }
    assert!(matches!(
        HalFrame::decode(&with_body(&frame, &wire[..15])),
        Err(ProtocolError::Truncated)
    ));
    let unknown_folder = body(&HalFrame::Event(HalEvent::Disc(DiscState::default())));
    assert_eq!(unknown_folder[10..12], [0xFF, 0xFF]);
}

#[test]
fn names_keep_missing_apart_from_empty() {
    assert!(body(&HalFrame::Event(HalEvent::DiscNames(DiscNames::default()))).is_empty());
    body(&HalFrame::Event(HalEvent::DiscNames(DiscNames {
        track: Some("Été".into()),
        artist: Some(String::new()),
        ..DiscNames::default()
    })));
}

#[test]
fn list_with_and_without_entry() {
    let mut list = DiscList {
        id: 7,
        is_root: false,
        folder: 2,
        folders: 1,
        tracks: 12,
        entry: None,
    };
    let head = body(&HalFrame::Event(HalEvent::DiscList(list.clone())));
    assert_eq!(head, [7, 0, 0, 0, 2, 0, 1, 0, 12, 0, 0, 0]);
    list.is_root = true;
    list.entry = Some(DiscEntry {
        kind: DiscEntryKind::Folder,
        index: 1,
        name: "Live".into(),
    });
    let frame = HalFrame::Event(HalEvent::DiscList(list));
    let entry = body(&frame);
    assert_eq!(entry[..12], [7, 1, 1, 0, 2, 0, 1, 0, 12, 0, 1, 0]);
    let mut bad = entry;
    bad[1] = 3;
    assert!(matches!(
        HalFrame::decode(&with_body(&frame, &bad)),
        Err(ProtocolError::InvalidField(_))
    ));
}

#[test]
fn commands_reject_unknown_ops_and_modes() {
    let frame = HalFrame::Command {
        id: 1,
        want_ack: true,
        cmd: HalCommand::Disc(DiscCommand::ListFolder {
            list: 5,
            folder: 0x0201,
        }),
    };
    assert_eq!(body(&frame), [14, 5, 1, 2]);
    for bad in [[0, 0, 0, 0], [15, 0, 0, 0], [8, 3, 0, 0], [9, 3, 0, 0]] {
        assert!(matches!(
            HalFrame::decode(&with_body(&frame, &bad)),
            Err(ProtocolError::InvalidField(_))
        ));
    }
    assert!(matches!(
        HalFrame::decode(&with_body(&frame, &[1])),
        Err(ProtocolError::Truncated)
    ));
}

#[test]
fn check_knows_what_the_drive_can_do() {
    use DiscCommand as C;
    let blocked =
        |r: Result<(), (AckStatus, _)>| matches!(r, Err((AckStatus::BlockedByInterlock, _)));
    let invalid = |r: Result<(), (AckStatus, _)>| matches!(r, Err((AckStatus::InvalidValue, _)));
    let with = |drive| DiscState {
        drive,
        ..DiscState::default()
    };

    for drive in [DiscDrive::NoAnswer, DiscDrive::Empty, DiscDrive::Ejecting] {
        assert!(blocked(C::Eject.check(&with(drive), None)));
        assert!(blocked(C::Play.check(&with(drive), None)));
    }
    for drive in [DiscDrive::Loading, DiscDrive::Fault] {
        assert_eq!(C::Eject.check(&with(drive), None), Ok(()));
        assert!(blocked(C::Play.check(&with(drive), None)));
    }

    let mut audio = DiscState {
        kind: DiscKind::Audio,
        tracks: 12,
        ..with(DiscDrive::Ready)
    };
    let track = |list, track| C::PlayTrack { list, track };
    assert_eq!(track(0, 12).check(&audio, None), Ok(()));
    for bad in [track(0, 0), track(0, 13), track(1, 1)] {
        assert!(invalid(bad.check(&audio, None)));
    }
    assert!(blocked(C::ListRoot.check(&audio, None)));
    assert!(invalid(
        C::SetRepeat(DiscRepeat::Folder).check(&audio, None)
    ));
    assert_eq!(C::SetShuffle(DiscShuffle::Disc).check(&audio, None), Ok(()));
    audio.tracks = 0;
    assert_eq!(track(0, 99).check(&audio, None), Ok(()));
    assert!(invalid(track(0, 100).check(&audio, None)));

    audio.playback = DiscPlayback::Rewind;
    assert!(blocked(C::Next.check(&audio, None)));
    assert_eq!(C::Play.check(&audio, None), Ok(()));

    let data = DiscState {
        kind: DiscKind::Data,
        tracks: 5,
        ..with(DiscDrive::Ready)
    };
    let list = DiscList {
        id: 4,
        is_root: true,
        folders: 2,
        tracks: 3,
        ..DiscList::default()
    };
    let folder = |list, folder| C::ListFolder { list, folder };
    assert_eq!(track(4, 3).check(&data, Some(&list)), Ok(()));
    assert_eq!(folder(4, 2).check(&data, Some(&list)), Ok(()));
    for bad in [
        track(4, 4),
        track(3, 1),
        track(0, 1),
        folder(4, 3),
        folder(4, 0),
        folder(5, 1),
        C::ListParent { list: 4 },
    ] {
        assert!(invalid(bad.check(&data, Some(&list))), "{bad:?}");
    }
    assert!(invalid(track(4, 1).check(&data, None)));
    // A drive that did not answer a list request leaves nothing to choose from.
    assert!(invalid(
        track(0, 0).check(&data, Some(&DiscList::default()))
    ));
}

#[test]
fn simulator_injection_roundtrip() {
    for sim in [
        SimDisc::Insert(DiscKind::Audio),
        SimDisc::Eject,
        SimDisc::Fault(DiscFault::TooHot),
    ] {
        body(&HalFrame::Command {
            id: 2,
            want_ack: true,
            cmd: HalCommand::SimInject(SimInject::Disc(sim)),
        });
    }
}

#[test]
fn only_clients_that_ask_get_disc_events() {
    for ev in [
        HalEvent::Disc(DiscState::default()),
        HalEvent::DiscNames(DiscNames::default()),
        HalEvent::DiscList(DiscList::default()),
    ] {
        assert_eq!(ev.required_guest_cap(), GUEST_CAP_DISC);
        assert!(!ev.requires_extended_telemetry());
    }
    let clock = HalEvent::VehicleClock(crate::hal::VehicleClockEvent::default());
    assert_eq!(clock.required_guest_cap(), GUEST_CAP_EXTENDED_TELEMETRY);
    assert_eq!(HalEvent::DoorUnlockWake.required_guest_cap(), 0);
}
