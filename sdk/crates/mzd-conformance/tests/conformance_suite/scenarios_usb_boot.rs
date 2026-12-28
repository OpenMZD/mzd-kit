// SPDX-License-Identifier: GPL-3.0-or-later
//! USB OS bundle prompt/opt-out, update modes, and boot-menu interlock conformance scenarios.

use super::client_helpers::{
    connect_hal, drain_input_until, is_healthy_present, recv_event_matching, send_cmd_expect,
    wait_for_ack, wait_shm_predicate,
};
use super::{CarStimulus, ConformanceBackend};
use mzd_protocol::{
    endpoint_path, AckStatus, CarKey, DrmYieldReason, HalAck, HalClient, HalCommand, HalEvent,
    HalFlags, HalFrame, HalOpcode, InputClient, InputKind, MzdHalHdr, RotaryId, StateShmReader,
    UsbBundleInfo, UsbUpdateMode, AMP_MAX_VOLUME_BOSE, BOOT_PROMPT_YIELD_TIMEOUT_MS,
    GUEST_CAP_BOOT_UI, INPUT_SOCK_FILE, STATE_SHM_FILE,
};
use std::thread;
use std::time::{Duration, Instant};

fn sample_usb_bundle(sha: &str, name: &str) -> UsbBundleInfo {
    UsbBundleInfo {
        present: true,
        can_install: true,
        has_initramfs: true,
        schema: 1,
        kernel_bytes: 4_194_304,
        initramfs_bytes: 2_097_152,
        total_bytes: 6_291_456,
        name: name.to_string(),
        version: "0.5.0".to_string(),
        board: "mazda-gen1-imx6q".to_string(),
        sha256: sha.to_string(),
        bundle_dir: "/run/mzd/usb-bundle/sda1".to_string(),
    }
}

fn send_raw_legacy_0b_usb_update(cli: &mut HalClient, id: u32) -> HalAck {
    let hdr = MzdHalHdr::new(
        HalOpcode::CmdUsbUpdate as u16,
        HalFlags::CMD | HalFlags::WANT_ACK,
        0,
        id,
        0,
    )
    .to_le_bytes();
    // SAFETY: `cli.raw_fd()` is an open connected Unix socket and `hdr` is a valid stack buffer.
    let n = unsafe { libc::send(cli.raw_fd(), hdr.as_ptr().cast(), hdr.len(), 0) };
    assert_eq!(n as usize, hdr.len());
    wait_for_ack(cli, id, Duration::from_secs(2))
}

fn verify_uncooperative_boot_prompt_non_lethal(
    b: &mut dyn ConformanceBackend,
    guest: &mut HalClient,
    shm: &StateShmReader,
    ctx: &str,
) {
    // Part A: Uncooperative default (`GUEST_CAP_BOOT_UI == 0`) Guest ignores BootPrompt past
    // 500 ms -> NON-LETHAL! Guest stays alive, GUEST_READY=1, healthy intact, DRM_FAILOVER=0.
    let bundle_a = sample_usb_bundle(&"a".repeat(64), "Greenlight OS A");
    b.stimulate(CarStimulus::UsbBundle(bundle_a.clone()));

    let mut saw_bundle = false;
    let mut saw_yield = false;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && (!saw_bundle || !saw_yield) {
        match guest.try_recv() {
            Ok(Some(HalFrame::Event(HalEvent::UsbBundleReady(info)))) if info == bundle_a => {
                saw_bundle = true;
            }
            Ok(Some(HalFrame::Event(HalEvent::YieldDrmMaster {
                reason: DrmYieldReason::BootPrompt,
                deadline_ms,
            }))) => {
                assert_eq!(deadline_ms, BOOT_PROMPT_YIELD_TIMEOUT_MS as u16, "[{ctx}]");
                saw_yield = true;
            }
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("[{ctx}] recv failed: {e}"),
        }
    }
    assert!(
        saw_bundle && saw_yield,
        "[{ctx}] expected EvtUsbBundleReady + EvtYieldDrmMaster(BootPrompt)"
    );
    assert!(
        !shm.read().is_drm_failover(),
        "[{ctx}] BootPrompt must wait for CmdDrmYielded"
    );

    b.advance_ms(u64::from(BOOT_PROMPT_YIELD_TIMEOUT_MS) + 25);
    assert!(
        !shm.read().is_drm_failover(),
        "[{ctx}] uncooperative BootPrompt timeout must NOT take DRM"
    );
    assert!(
        shm.read().is_guest_ready() && is_healthy_present(b.run_dir()),
        "[{ctx}] BootPrompt timeout MUST BE NON-LETHAL (never evict Guest)"
    );
    send_cmd_expect(
        guest,
        2,
        HalCommand::GuestHeartbeat { seq: 1 },
        AckStatus::Ok,
        ctx,
    );

    b.stimulate(CarStimulus::UsbBundle(UsbBundleInfo::absent()));
    recv_event_matching(guest, Duration::from_secs(1), |ev| match ev {
        HalEvent::UsbBundleReady(info) if !info.present => Some(()),
        _ => None,
    });
}

fn enter_cooperative_boot_prompt(
    b: &mut dyn ConformanceBackend,
    guest: &mut HalClient,
    shm: &StateShmReader,
    cmd_id: u32,
    bundle: UsbBundleInfo,
    ctx: &str,
) {
    b.stimulate(CarStimulus::UsbBundle(bundle));
    recv_event_matching(guest, Duration::from_secs(1), |ev| match ev {
        HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::BootPrompt,
            ..
        } => Some(()),
        _ => None,
    });
    send_cmd_expect(guest, cmd_id, HalCommand::DrmYielded, AckStatus::Ok, ctx);
    let prompt_snap = wait_shm_predicate(shm, Duration::from_secs(1), |s| {
        s.is_drm_failover() && !s.is_reverse()
    });
    assert!(prompt_snap.is_guest_ready(), "[{ctx}]");
}

fn verify_cooperative_prompt_input_and_reverse_preempt(
    b: &mut dyn ConformanceBackend,
    guest: &mut HalClient,
    inp: &mut InputClient,
    shm: &StateShmReader,
    ctx: &str,
) {
    // Part B: Cooperative yield -> DRM_FAILOVER=1 (outside Reverse), non-volume input isolated
    // from Guest while volume knob still works in Layer 1, and FMVSS 111 Reverse preempts cleanly
    // with zero second yield and zero red-light re-pop after Reverse exits.
    enter_cooperative_boot_prompt(
        b,
        guest,
        shm,
        3,
        sample_usb_bundle(&"b".repeat(64), "Greenlight OS B"),
        ctx,
    );

    // Non-volume Commander/Home input is consumed by hosted prompt (not forwarded to Guest),
    // while Layer-1 volume knob still works!
    let v0 = shm.read().volume;
    b.stimulate(CarStimulus::CommanderRotary(2));
    b.stimulate(CarStimulus::ButtonTap(CarKey::Home));
    b.stimulate(CarStimulus::VolumeKnob(1));
    wait_shm_predicate(shm, Duration::from_secs(1), |s| {
        s.volume == (v0 + 1).min(AMP_MAX_VOLUME_BOSE)
    });

    // Reverse preempts BootPrompt immediately (no second EvtYieldDrmMaster required!).
    while matches!(guest.try_recv(), Ok(Some(_))) {}
    b.stimulate(CarStimulus::Reverse(true));
    wait_shm_predicate(shm, Duration::from_secs(1), |s| {
        s.is_reverse() && s.is_drm_failover()
    });
    while let Ok(Some(frame)) = guest.try_recv() {
        assert!(
            !matches!(frame, HalFrame::Event(HalEvent::YieldDrmMaster { .. })),
            "[{ctx}] already-yielded Guest must NOT get a second EvtYieldDrmMaster on Reverse preemption"
        );
    }

    // Reverse exits -> returns cleanly to Guest with NO re-pop of the preempted BootPrompt.
    b.stimulate(CarStimulus::Reverse(false));
    wait_shm_predicate(shm, Duration::from_secs(1), |s| {
        !s.is_reverse() && !s.is_drm_failover()
    });
    b.advance_ms(50);
    assert!(
        !shm.read().is_drm_failover(),
        "[{ctx}] preempted BootPrompt must stay dismissed until USB re-insert"
    );

    // Emit sentinel Commander rotary after prompt exited -> verify NONE of the input sent during
    // BootPrompt leaked onto input.sock!
    b.stimulate(CarStimulus::CommanderRotary(3));
    let rx_inputs = drain_input_until(inp, Duration::from_secs(1), |ev| {
        ev.kind == InputKind::Rotary as u8 && ev.code == RotaryId::Commander as u8 && ev.x == 3
    });
    assert_eq!(
        rx_inputs.len(),
        1,
        "[{ctx}] non-volume input during BootPrompt MUST NOT leak to input.sock: {rx_inputs:?}"
    );
}

pub fn scenario_usb_bundle_default_non_lethal_yield_cooperative_prompt_and_preemption(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let mut inp = InputClient::connect(&endpoint_path(b.run_dir(), INPUT_SOCK_FILE)).unwrap();
    let (mut guest, _, _) = connect_hal(b.run_dir());

    send_cmd_expect(
        &mut guest,
        1,
        HalCommand::GuestReady { caps: 0 },
        AckStatus::Ok,
        ctx,
    );
    assert!(shm.read().is_guest_ready(), "[{ctx}]");
    assert!(is_healthy_present(b.run_dir()), "[{ctx}]");

    verify_uncooperative_boot_prompt_non_lethal(b, &mut guest, &shm, ctx);
    verify_cooperative_prompt_input_and_reverse_preempt(b, &mut guest, &mut inp, &shm, ctx);

    // Part C: USB unplug and vehicle motion both preempt an active BootPrompt immediately.
    b.stimulate(CarStimulus::UsbBundle(UsbBundleInfo::absent()));
    enter_cooperative_boot_prompt(
        b,
        &mut guest,
        &shm,
        4,
        sample_usb_bundle(&"c".repeat(64), "Greenlight OS C"),
        ctx,
    );
    b.stimulate(CarStimulus::UsbBundle(UsbBundleInfo::absent()));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| !s.is_drm_failover());

    enter_cooperative_boot_prompt(
        b,
        &mut guest,
        &shm,
        5,
        sample_usb_bundle(&"d".repeat(64), "Greenlight OS D"),
        ctx,
    );

    // Motion preempts immediately and stopping at a red light does not re-pop.
    b.stimulate(CarStimulus::WheelSpeed(150));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| !s.is_drm_failover());
    b.stimulate(CarStimulus::WheelSpeed(0));
    b.advance_ms(50);
    assert!(
        !shm.read().is_drm_failover(),
        "[{ctx}] stopping after motion preemption must not re-pop dismissed BootPrompt"
    );
}

fn verify_usb_update_modes_and_interlocks(
    b: &mut dyn ConformanceBackend,
    guest: &mut HalClient,
    shm: &StateShmReader,
    ctx: &str,
) {
    // Parked + healthy battery: Try, Install, and legacy 0-byte CmdUsbUpdate all succeed.
    send_cmd_expect(
        guest,
        4,
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Try,
        },
        AckStatus::Ok,
        ctx,
    );
    send_cmd_expect(
        guest,
        5,
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Install,
        },
        AckStatus::Ok,
        ctx,
    );
    let legacy_ack = send_raw_legacy_0b_usb_update(guest, 6);
    assert_eq!(
        legacy_ack.status,
        AckStatus::Ok,
        "[{ctx}] legacy 0-byte CmdUsbUpdate must default to Install and succeed when parked"
    );

    // Motion interlock blocks BOTH Try and Install!
    b.stimulate(CarStimulus::WheelSpeed(200));
    wait_shm_predicate(shm, Duration::from_secs(1), |s| s.speed_kph_x10 == 200);
    send_cmd_expect(
        guest,
        7,
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Try,
        },
        AckStatus::BlockedByInterlock,
        ctx,
    );
    send_cmd_expect(
        guest,
        8,
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Install,
        },
        AckStatus::BlockedByInterlock,
        ctx,
    );

    // Reverse interlock blocks Try cleanly even when speed is 0.
    b.stimulate(CarStimulus::WheelSpeed(0));
    wait_shm_predicate(shm, Duration::from_secs(1), |s| s.speed_kph_x10 == 0);
    b.stimulate(CarStimulus::Reverse(true));
    wait_shm_predicate(shm, Duration::from_secs(1), |s| s.is_reverse());
    send_cmd_expect(
        guest,
        9,
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Try,
        },
        AckStatus::BlockedByInterlock,
        ctx,
    );
    b.stimulate(CarStimulus::Reverse(false));
    wait_shm_predicate(shm, Duration::from_secs(1), |s| !s.is_reverse());

    // After USB removal, CmdUsbUpdate returns BadRequest again.
    b.stimulate(CarStimulus::UsbBundle(UsbBundleInfo::absent()));
    recv_event_matching(guest, Duration::from_secs(1), |ev| match ev {
        HalEvent::UsbBundleReady(info) if !info.present => Some(()),
        _ => None,
    });
    send_cmd_expect(
        guest,
        10,
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Try,
        },
        AckStatus::BadRequest,
        ctx,
    );
}

pub fn scenario_usb_bundle_opt_out_guest_cap_boot_ui_zero_interference_and_update_modes(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let (mut guest, _, _) = connect_hal(b.run_dir());

    send_cmd_expect(
        &mut guest,
        1,
        HalCommand::GuestReady {
            caps: GUEST_CAP_BOOT_UI,
        },
        AckStatus::Ok,
        ctx,
    );

    // Without a verified USB bundle, CmdUsbUpdate rejects fail-closed with BadRequest.
    send_cmd_expect(
        &mut guest,
        2,
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Try,
        },
        AckStatus::BadRequest,
        ctx,
    );
    send_cmd_expect(
        &mut guest,
        3,
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Install,
        },
        AckStatus::BadRequest,
        ctx,
    );

    // Insert verified USB bundle -> opt-out Guest receives EvtUsbBundleReady + Lifecycle
    // with ZERO EvtYieldDrmMaster and ZERO DRM_FAILOVER!
    let bundle = sample_usb_bundle(&"e".repeat(64), "Custom OS 1.0");
    b.stimulate(CarStimulus::UsbBundle(bundle.clone()));
    let got_bundle = recv_event_matching(&mut guest, Duration::from_secs(1), |ev| match ev {
        HalEvent::UsbBundleReady(info) if info.present => Some(info.clone()),
        _ => None,
    });
    assert_eq!(got_bundle, bundle, "[{ctx}]");

    b.advance_ms(1_000);
    assert!(
        !shm.read().is_drm_failover(),
        "[{ctx}] GUEST_CAP_BOOT_UI=1 must have zero DRM interference"
    );
    while let Ok(Some(frame)) = guest.try_recv() {
        assert!(
            !matches!(frame, HalFrame::Event(HalEvent::YieldDrmMaster { .. })),
            "[{ctx}] GUEST_CAP_BOOT_UI=1 must NOT receive EvtYieldDrmMaster"
        );
    }

    // Newly connecting client receives EvtUsbBundleReady replay on connect!
    let (mut late_cli, _, initial) = connect_hal(b.run_dir());
    let mut replayed = initial.iter().find_map(|ev| match ev {
        HalEvent::UsbBundleReady(info) if info.present => Some(info.clone()),
        _ => None,
    });
    if replayed.is_none() {
        replayed = Some(recv_event_matching(
            &mut late_cli,
            Duration::from_secs(1),
            |ev| match ev {
                HalEvent::UsbBundleReady(info) if info.present => Some(info.clone()),
                _ => None,
            },
        ));
    }
    assert_eq!(replayed.as_ref(), Some(&bundle), "[{ctx}]");
    drop(late_cli);

    verify_usb_update_modes_and_interlocks(b, &mut guest, &shm, ctx);
}

/// Scenario 12: Additive `CmdEnterBootMenu` (`0x0169`) fails closed when moving or in Reverse and
/// succeeds cleanly when parked with ACC ON.
pub fn scenario_enter_boot_menu_interlock_and_parked_handover(b: &mut dyn ConformanceBackend) {
    let ctx = b.name();
    let (mut hal, _, _) = connect_hal(b.run_dir());

    // Moving -> blocked by interlock.
    b.stimulate(CarStimulus::WheelSpeed(150));
    send_cmd_expect(
        &mut hal,
        1,
        HalCommand::EnterBootMenu,
        AckStatus::BlockedByInterlock,
        ctx,
    );

    // Stopped but in Reverse -> blocked by interlock.
    b.stimulate(CarStimulus::WheelSpeed(0));
    b.stimulate(CarStimulus::Reverse(true));
    send_cmd_expect(
        &mut hal,
        2,
        HalCommand::EnterBootMenu,
        AckStatus::BlockedByInterlock,
        ctx,
    );

    // Parked & non-Reverse -> accepted cleanly.
    b.stimulate(CarStimulus::Reverse(false));
    send_cmd_expect(&mut hal, 3, HalCommand::EnterBootMenu, AckStatus::Ok, ctx);
}
