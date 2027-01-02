// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure `/run/mzd/*` client helpers shared across conformance scenarios.

use mzd_protocol::{
    endpoint_path, AckStatus, HalAck, HalClient, HalCommand, HalEvent, HalFlags, HalFrame,
    HalHello, InputClient, MzdHalHdr, MzdInputEvent, StateShmReader, GUEST_CAP_BOOT_UI,
    GUEST_CAP_EXTENDED_TELEMETRY, GUEST_CAP_REVERSE_RENDER, HAL_SOCK_FILE, HEALTHY_FILE,
};
use std::fs;
use std::io;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

pub fn connect_hal(run_dir: &Path) -> (HalClient, HalHello, Vec<HalEvent>) {
    let mut cli =
        HalClient::connect(&endpoint_path(run_dir, HAL_SOCK_FILE)).expect("connect hal.sock");
    cli.set_nonblocking(true).expect("nb");
    let (hello, initial) = drain_connect_burst(&mut cli);
    (cli, hello, initial)
}

pub fn drain_connect_burst(cli: &mut HalClient) -> (HalHello, Vec<HalEvent>) {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut hello: Option<HalHello> = None;
    let mut events = Vec::with_capacity(9);
    while Instant::now() < deadline && (hello.is_none() || events.len() < 9) {
        match cli.try_recv() {
            Ok(Some(HalFrame::Hello(h))) => hello = Some(*h),
            Ok(Some(HalFrame::Event(ev))) => events.push(ev),
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("hal.sock connect burst failed: {e}"),
        }
    }
    (hello.expect("missing EvtHello in connect burst"), events)
}

/// Wrapper around a [`HalAck`] whose `status` has already been asserted by [`send_cmd_expect`].
pub struct VerifiedAck(pub HalAck);

impl std::ops::Deref for VerifiedAck {
    type Target = HalAck;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub fn send_cmd_expect(
    cli: &mut HalClient,
    id: u32,
    cmd: HalCommand,
    expected: AckStatus,
    ctx: &str,
) -> (VerifiedAck, Vec<HalEvent>) {
    cli.send_cmd(id, true, cmd)
        .unwrap_or_else(|e| panic!("[{ctx}] send_cmd id={id} failed: {e}"));
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut events = Vec::new();
    while Instant::now() < deadline {
        match cli.try_recv() {
            Ok(Some(HalFrame::Ack { id: got, ack })) if got == id => {
                assert_eq!(
                    ack.status, expected,
                    "[{ctx}] unexpected AckStatus for id={id}: {ack:?}"
                );
                return (VerifiedAck(ack), events);
            }
            Ok(Some(HalFrame::Event(ev))) => events.push(ev),
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("[{ctx}] recv ack id={id} failed: {e}"),
        }
    }
    panic!("[{ctx}] timed out waiting for Ack id={id}");
}

pub fn wait_for_ack(cli: &mut HalClient, id: u32, timeout: Duration) -> HalAck {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match cli.try_recv() {
            Ok(Some(HalFrame::Ack { id: got, ack })) if got == id => return ack,
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("wait_for_ack id={id} failed: {e}"),
        }
    }
    panic!("timed out waiting for Ack id={id}");
}

pub fn recv_event_matching<T>(
    cli: &mut HalClient,
    timeout: Duration,
    mut pred: impl FnMut(&HalEvent) -> Option<T>,
) -> T {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match cli.try_recv() {
            Ok(Some(HalFrame::Event(ev))) => {
                if let Some(found) = pred(&ev) {
                    return found;
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("recv_event_matching failed: {e}"),
        }
    }
    panic!("timed out waiting for matching HalEvent");
}

pub fn recv_connect_or_live_event<T>(
    initial: &[HalEvent],
    cli: &mut HalClient,
    timeout: Duration,
    mut pred: impl FnMut(&HalEvent) -> Option<T>,
) -> T {
    if let Some(found) = initial.iter().find_map(&mut pred) {
        return found;
    }
    recv_event_matching(cli, timeout, pred)
}

pub fn drain_events_for(cli: &mut HalClient, window: Duration) -> Vec<HalEvent> {
    let deadline = Instant::now() + window;
    let mut out = Vec::new();
    while Instant::now() < deadline {
        match cli.try_recv() {
            Ok(Some(HalFrame::Event(ev))) => out.push(ev),
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("drain_events_for failed: {e}"),
        }
    }
    out
}

pub fn recv_hello_matching(
    cli: &mut HalClient,
    timeout: Duration,
    mut pred: impl FnMut(&HalHello) -> bool,
) -> HalHello {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match cli.try_recv() {
            Ok(Some(HalFrame::Hello(h))) if pred(&h) => return *h,
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("recv_hello_matching failed: {e}"),
        }
    }
    panic!("timed out waiting for matching HalHello");
}

pub fn drain_input_until<F>(
    inp: &mut InputClient,
    timeout: Duration,
    mut stop_pred: F,
) -> Vec<MzdInputEvent>
where
    F: FnMut(&MzdInputEvent) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    while Instant::now() < deadline {
        match inp.try_recv() {
            Ok(Some(ev)) => {
                let done = stop_pred(&ev);
                out.push(ev);
                if done {
                    return out;
                }
            }
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("input.sock read failed: {e}"),
        }
    }
    panic!("timed out waiting for sentinel event on input.sock (received: {out:?})");
}

pub fn wait_shm_predicate(
    shm: &StateShmReader,
    timeout: Duration,
    mut pred: impl FnMut(&mzd_protocol::StateSnapshot) -> bool,
) -> mzd_protocol::StateSnapshot {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(s) = shm.try_read() {
            if pred(&s) {
                return s;
            }
        }
        thread::sleep(Duration::from_millis(2));
    }
    let last = shm.read();
    panic!("timed out waiting for state.shm predicate (last snapshot: {last:?})");
}

pub fn is_healthy_present(run_dir: &Path) -> bool {
    fs::symlink_metadata(endpoint_path(run_dir, HEALTHY_FILE))
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false)
}

pub fn send_raw_header(cli: &HalClient, opcode: u16, id: u32) {
    let hdr = MzdHalHdr::new(opcode, HalFlags::CMD | HalFlags::WANT_ACK, 0, id, 0).to_le_bytes();
    // SAFETY: `cli.raw_fd()` is an open connected Unix socket and `hdr` is a valid stack buffer.
    let n = unsafe { libc::send(cli.raw_fd(), hdr.as_ptr().cast(), hdr.len(), 0) };
    assert_eq!(n as usize, hdr.len());
}

pub fn send_raw_unknown_opcode(hal_path: &Path) -> AckStatus {
    let mut cli = HalClient::connect(hal_path).expect("connect probe");
    cli.set_nonblocking(true).expect("nb");
    let _ = drain_connect_burst(&mut cli);
    send_raw_header(&cli, 0x01FE, 999);

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match cli.try_recv() {
            Ok(Some(HalFrame::Ack { ack, .. })) => return ack.status,
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(mzd_protocol::ProtocolError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return AckStatus::UnknownOpcode;
            }
            Err(e) => panic!("unknown opcode probe failed: {e}"),
        }
    }
    panic!("timed out waiting for UnknownOpcode rejection");
}

pub fn connect_opt_in_pre_ack_events(run_dir: &Path, id: u32, ctx: &str) -> Vec<HalEvent> {
    let (mut late, _, _) = connect_hal(run_dir);
    let (_ack, pre_ack) = send_cmd_expect(
        &mut late,
        id,
        HalCommand::GuestReady {
            caps: GUEST_CAP_EXTENDED_TELEMETRY,
        },
        AckStatus::Ok,
        ctx,
    );
    pre_ack
}

/// Connects a legacy client (without `GUEST_CAP_EXTENDED_TELEMETRY`) and an opted-in client,
/// verifying that neither connect burst nor legacy `CmdGuestReady` emits gated extended events.
pub fn connect_legacy_and_opt_in_clients(
    run_dir: &Path,
    ctx: &str,
    id_base: u32,
    label: &str,
    is_gated: impl Fn(&HalEvent) -> bool,
) -> (HalClient, HalClient) {
    let (mut legacy, _, legacy_init) = connect_hal(run_dir);
    assert!(
        !legacy_init.iter().any(&is_gated),
        "[{ctx}] connect burst must never include {label}"
    );
    let (_ack_leg, leg_events) = send_cmd_expect(
        &mut legacy,
        id_base,
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER | GUEST_CAP_BOOT_UI,
        },
        AckStatus::Ok,
        ctx,
    );
    assert!(
        !leg_events.iter().any(&is_gated),
        "[{ctx}] legacy CmdGuestReady must never receive {label}"
    );

    let (mut opt_in, _, opt_init) = connect_hal(run_dir);
    assert!(
        !opt_init.iter().any(&is_gated),
        "[{ctx}] pre-opt-in connect burst must never include {label}"
    );
    let _ = send_cmd_expect(
        &mut opt_in,
        id_base + 1,
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER | GUEST_CAP_BOOT_UI | GUEST_CAP_EXTENDED_TELEMETRY,
        },
        AckStatus::Ok,
        ctx,
    );
    while matches!(opt_in.try_recv(), Ok(Some(_))) {}
    while matches!(legacy.try_recv(), Ok(Some(_))) {}
    (legacy, opt_in)
}

/// Waits briefly and asserts a legacy client received zero gated extended-telemetry frames.
pub fn assert_legacy_received_none(
    legacy: &mut HalClient,
    ctx: &str,
    label: &str,
    is_gated: impl Fn(&HalEvent) -> bool,
) {
    thread::sleep(Duration::from_millis(30));
    while let Ok(Some(frame)) = legacy.try_recv() {
        if let HalFrame::Event(ref ev) = frame {
            assert!(
                !is_gated(ev),
                "[{ctx}] legacy client must NEVER receive {label}: {frame:?}"
            );
        }
    }
}
