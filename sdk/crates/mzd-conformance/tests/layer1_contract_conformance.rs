// SPDX-License-Identifier: GPL-3.0-or-later
//! Dual-backend conformance tests for additive Layer-1 `PROTOCOL_V1` contracts:
//! - Normalized `DisplayPowerMode` (`MzdStateShm` byte 40 + `EvtPower` byte 5, incl. crank ride-through)
//! - Opt-in Bluetooth pairing edge events (`EvtBtDeviceBonded` `0x0023`, `EvtBtPairingEnded` `0x0024`)
//!   shielded strictly behind `GUEST_CAP_BT_PAIRING_EVENTS` (`1 << 3`)
//! - Per-trim `VEH_SETTING_DESC` bounds (`DoorLockMode` MT/AT5/AT6), `450 ms` BCM echo guard, and
//!   canonical `CmdSetHudBrightness` normalization (`-20..=+20 <-> 0..=100%`).

use mzd_protocol::{
    endpoint_path, hud_brightness_pct_to_step, AckStatus, BluetoothDevice, BtPairingEndReason,
    DisplayPowerMode, HalAck, HalClient, HalCommand, HalEvent, HalFrame, HalHello, IgnitionState,
    MzdFlags, PowerPhase, SimInject, StateShmReader, VehicleRegion, VehicleSettingKey,
    VehicleSettingValue, GUEST_CAP_BOOT_UI, GUEST_CAP_BT_PAIRING_EVENTS,
    GUEST_CAP_EXTENDED_TELEMETRY, GUEST_CAP_REVERSE_RENDER, HAL_SOCK_FILE, STATE_SHM_FILE,
};
use mzd_vm::sim_server::SimServerHandle;
use mzdd_core::bus::{HwBusEvent, VehicleSettingsBusDelta};
use mzdd_core::engine::{BtBackendUpdate, BtHwCommand, EngineConfig, MzdCoreEngine};
use mzdd_core::power::{PowerConfig, ACC_OFF_DEBOUNCE_MS};
use mzdd_core::reverse::DualSourceReverse;
use mzdd_core::server::{merge_step, MzdRuntimeServer};
use mzdd_core::settings::SETTING_TX_SETTLE_MS;
use mzdd_core::tuner::OemBusTxPolicy;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_run_dir(tag: &str) -> PathBuf {
    let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/mzdc-l1-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir conformance run_dir");
    dir
}

enum L1Stim {
    AccOffGenuine,
    AccOn,
    BtColdBootHydrate(Vec<BluetoothDevice>),
    BtDevices(Vec<BluetoothDevice>),
}

trait L1Backend {
    fn name(&self) -> &'static str;
    fn run_dir(&self) -> &Path;
    fn stimulate(&mut self, stim: L1Stim);
    fn advance_ms(&mut self, delta_ms: u64);
}

enum MzddStim {
    GpioAcc(bool),
    BusEvent(HwBusEvent),
    BtUpdate(BtBackendUpdate),
    AdvanceAndTick(u64),
}

struct MzddInbox {
    queue: Mutex<(VecDeque<MzddStim>, u64)>,
    done_cv: Condvar,
}

struct RealMzddL1Backend {
    run_dir: PathBuf,
    inbox: Arc<MzddInbox>,
    wakeup: mzdd_core::server::WakeupHandle,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl RealMzddL1Backend {
    fn start(init_acc_on: bool, prewake_enabled: bool, bcm_live_tx_enabled: bool) -> Self {
        let run_dir = unique_run_dir("mzdd");
        let guest_dir = run_dir.join("guest");
        let rev = Arc::new(DualSourceReverse::new());
        let cfg = EngineConfig {
            board_id: "mazda-gen1-l1".to_string(),
            bose_amp: true,
            region: VehicleRegion::NorthAmerica,
            allow_sim_inject: false,
            guest_storage_path: guest_dir.to_string_lossy().into_owned(),
            power: PowerConfig {
                prewake_enabled,
                init_acc_on,
                ..PowerConfig::default()
            },
            oem_policy: OemBusTxPolicy {
                bcm_live_tx: bcm_live_tx_enabled,
                ..OemBusTxPolicy::default()
            },
            stock_backup_verified: true,
            ..EngineConfig::default()
        };
        let mut engine = MzdCoreEngine::new(cfg, rev);
        engine.set_hal_ready(true);
        if init_acc_on {
            let _ = engine.power.on_ignition(IgnitionState::Run, 0);
        }
        let _ = engine.power.on_battery_mv(12_600, 0);
        let _ = engine.on_bus_alive(0);

        let mut server =
            MzdRuntimeServer::bind(&run_dir, guest_dir, engine).expect("bind MzdRuntimeServer");
        server.publish_shm();

        let clock_offset = server.clock_offset_handle();
        let wakeup = server.wakeup_handle();
        let inbox = Arc::new(MzddInbox {
            queue: Mutex::new((VecDeque::new(), 0)),
            done_cv: Condvar::new(),
        });
        let inbox_bg = Arc::clone(&inbox);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let join = thread::Builder::new()
            .name("conformance-l1-mzdd".to_string())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    server.wait_readable(5);
                    let mut agg = server.poll_sockets();
                    let mut batch = Vec::new();
                    {
                        let mut g = inbox_bg.queue.lock().unwrap();
                        while let Some(item) = g.0.pop_front() {
                            batch.push(item);
                        }
                    }
                    let processed = !batch.is_empty();
                    for item in batch {
                        let now_ms = server.monotonic_ms();
                        match item {
                            MzddStim::GpioAcc(acc) => {
                                merge_step(&mut agg, server.engine.on_gpio106_acc(acc, now_ms));
                            }
                            MzddStim::BusEvent(ev) => {
                                merge_step(&mut agg, server.engine.on_bus_events(&[ev], now_ms));
                            }
                            MzddStim::BtUpdate(upd) => {
                                merge_step(
                                    &mut agg,
                                    server.engine.on_bt_backend_update(upd, now_ms),
                                );
                            }
                            MzddStim::AdvanceAndTick(delta_ms) => {
                                clock_offset.fetch_add(delta_ms, Ordering::AcqRel);
                                let next_ms = server.monotonic_ms();
                                merge_step(&mut agg, server.engine.tick(next_ms));
                            }
                        }
                    }
                    let now_ms = server.monotonic_ms();
                    merge_step(&mut agg, server.engine.tick(now_ms));
                    // Mirror live BlueZ D-Bus adapter confirmations for issued pairing commands.
                    for bt_cmd in std::mem::take(&mut agg.bt_commands) {
                        let confirm = match bt_cmd {
                            BtHwCommand::StartPairing { .. } => {
                                Some(BtBackendUpdate::AdapterState {
                                    discoverable: true,
                                    pairable: true,
                                })
                            }
                            BtHwCommand::CancelPairing => Some(BtBackendUpdate::AdapterState {
                                discoverable: false,
                                pairable: false,
                            }),
                            _ => None,
                        };
                        if let Some(upd) = confirm {
                            merge_step(&mut agg, server.engine.on_bt_backend_update(upd, now_ms));
                        }
                    }
                    server.dispatch_outputs(&mut agg);
                    if processed {
                        let mut g = inbox_bg.queue.lock().unwrap();
                        g.1 = g.1.wrapping_add(1);
                        inbox_bg.done_cv.notify_all();
                    }
                }
            })
            .expect("spawn mzdd l1 backend");

        Self {
            run_dir,
            inbox,
            wakeup,
            stop,
            join: Some(join),
        }
    }

    fn push(&mut self, stim: MzddStim) {
        let mut g = self.inbox.queue.lock().unwrap();
        let before = g.1;
        g.0.push_back(stim);
        drop(g);
        self.wakeup.wake();

        let mut g = self.inbox.queue.lock().unwrap();
        while g.1 == before {
            g = self.inbox.done_cv.wait(g).unwrap();
        }
    }
}

impl Drop for RealMzddL1Backend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wakeup.wake();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        let _ = fs::remove_dir_all(&self.run_dir);
    }
}

impl L1Backend for RealMzddL1Backend {
    fn name(&self) -> &'static str {
        "real_mzdd_core"
    }

    fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    fn stimulate(&mut self, stim: L1Stim) {
        match stim {
            L1Stim::AccOffGenuine => {
                self.push(MzddStim::GpioAcc(false));
                self.push(MzddStim::AdvanceAndTick(ACC_OFF_DEBOUNCE_MS));
            }
            L1Stim::AccOn => self.push(MzddStim::GpioAcc(true)),
            L1Stim::BtColdBootHydrate(devices) => {
                // Mirror real `bt_worker` boot order: deliver initial BlueZ GetManagedObjects
                // devices BEFORE `BtBackendUpdate::Ready(true)`.
                self.push(MzddStim::BtUpdate(BtBackendUpdate::Devices(devices)));
                self.push(MzddStim::BtUpdate(BtBackendUpdate::Ready(true)));
            }
            L1Stim::BtDevices(devices) => {
                self.push(MzddStim::BtUpdate(BtBackendUpdate::Devices(devices)));
            }
        }
    }

    fn advance_ms(&mut self, delta_ms: u64) {
        self.push(MzddStim::AdvanceAndTick(delta_ms));
    }
}

struct MzdVmL1Backend {
    run_dir: PathBuf,
    _handle: SimServerHandle,
    clock_offset: Arc<AtomicU64>,
    injector: HalClient,
    inj_id: u32,
}

impl MzdVmL1Backend {
    fn start() -> Self {
        let run_dir = unique_run_dir("vm");
        let clock_offset = Arc::new(AtomicU64::new(0));
        let handle = SimServerHandle::start_with_clock(&run_dir, Arc::clone(&clock_offset))
            .expect("start mzd-vm mock");
        let mut injector =
            HalClient::connect(&endpoint_path(&run_dir, HAL_SOCK_FILE)).expect("connect injector");
        injector.set_nonblocking(true).expect("nb");
        let _ = drain_connect_burst(&mut injector);
        Self {
            run_dir,
            _handle: handle,
            clock_offset,
            injector,
            inj_id: 90_000,
        }
    }

    fn send_inject(&mut self, inj: SimInject) {
        let id = self.inj_id;
        self.inj_id = self.inj_id.wrapping_add(1).max(1);
        self.injector
            .send_cmd(id, true, HalCommand::SimInject(inj))
            .expect("send SimInject");
        let ack = wait_for_ack(&mut self.injector, id, Duration::from_secs(2));
        assert_eq!(ack.status, AckStatus::Ok, "SimInject rejected: {ack:?}");
    }
}

impl Drop for MzdVmL1Backend {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.run_dir);
    }
}

impl L1Backend for MzdVmL1Backend {
    fn name(&self) -> &'static str {
        "mzd_vm_mock"
    }

    fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    fn stimulate(&mut self, stim: L1Stim) {
        match stim {
            L1Stim::AccOffGenuine => self.send_inject(SimInject::Acc {
                on: false,
                ignition: IgnitionState::Off,
            }),
            L1Stim::AccOn => self.send_inject(SimInject::Acc {
                on: true,
                ignition: IgnitionState::Run,
            }),
            L1Stim::BtColdBootHydrate(devices) | L1Stim::BtDevices(devices) => {
                self.send_inject(SimInject::BtDevices(devices));
            }
        }
    }

    fn advance_ms(&mut self, delta_ms: u64) {
        self.clock_offset.fetch_add(delta_ms, Ordering::AcqRel);
        thread::sleep(Duration::from_millis(20));
    }
}

fn connect_hal(run_dir: &Path) -> (HalClient, HalHello, Vec<HalEvent>) {
    let mut cli =
        HalClient::connect(&endpoint_path(run_dir, HAL_SOCK_FILE)).expect("connect hal.sock");
    cli.set_nonblocking(true).expect("nb");
    let (hello, initial) = drain_connect_burst(&mut cli);
    (cli, hello, initial)
}

fn drain_connect_burst(cli: &mut HalClient) -> (HalHello, Vec<HalEvent>) {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut hello: Option<HalHello> = None;
    let mut events = Vec::with_capacity(9);
    while Instant::now() < deadline && (hello.is_none() || events.len() < 9) {
        match cli.try_recv() {
            Ok(Some(HalFrame::Hello(h))) => hello = Some(*h),
            Ok(Some(HalFrame::Event(ev))) => events.push(ev),
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("connect burst failed: {e}"),
        }
    }
    (hello.expect("missing EvtHello"), events)
}

fn wait_for_ack(cli: &mut HalClient, id: u32, timeout: Duration) -> HalAck {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match cli.try_recv() {
            Ok(Some(HalFrame::Ack { id: got, ack })) if got == id => return ack,
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("wait_for_ack failed: {e}"),
        }
    }
    panic!("timed out waiting for Ack id={id}");
}

fn send_cmd_expect(cli: &mut HalClient, id: u32, cmd: HalCommand, expected: AckStatus) {
    cli.send_cmd(id, true, cmd).expect("send_cmd");
    let ack = wait_for_ack(cli, id, Duration::from_secs(2));
    assert_eq!(ack.status, expected, "unexpected AckStatus: {ack:?}");
}

fn recv_event_matching<T>(
    cli: &mut HalClient,
    timeout: Duration,
    mut pred: impl FnMut(&HalEvent) -> Option<T>,
) -> T {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match cli.try_recv() {
            Ok(Some(HalFrame::Event(ev))) => {
                if let Some(val) = pred(&ev) {
                    return val;
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("recv_event_matching failed: {e}"),
        }
    }
    panic!("timed out waiting for matching HalEvent");
}

fn drain_events_for(cli: &mut HalClient, window: Duration) -> Vec<HalEvent> {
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

fn recv_hello_matching(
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

fn run_display_power_mode_scenario(b: &mut dyn L1Backend) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let (mut hal, _, initial) = connect_hal(b.run_dir());

    let snap0 = shm.read();
    assert!(
        snap0.has_flag(MzdFlags::HAS_DISPLAY_POWER_MODE),
        "[{ctx}] state.shm must set HAS_DISPLAY_POWER_MODE"
    );
    assert_eq!(
        snap0.display_power_mode(),
        DisplayPowerMode::Awake,
        "[{ctx}]"
    );
    assert!(snap0.is_display_awake(), "[{ctx}]");
    assert!(
        initial.iter().any(|ev| matches!(
            ev,
            HalEvent::Power {
                display_power_mode: DisplayPowerMode::Awake,
                ..
            }
        )),
        "[{ctx}] initial EvtPower must carry DisplayPowerMode::Awake"
    );

    b.stimulate(L1Stim::AccOffGenuine);
    let q_mode = recv_event_matching(&mut hal, Duration::from_secs(2), |ev| match ev {
        HalEvent::Power {
            display_power_mode: DisplayPowerMode::Quiescing,
            ..
        } => Some(DisplayPowerMode::Quiescing),
        _ => None,
    });
    assert_eq!(q_mode, DisplayPowerMode::Quiescing, "[{ctx}]");
    let snap_q = shm.read();
    assert!(snap_q.has_flag(MzdFlags::HAS_DISPLAY_POWER_MODE), "[{ctx}]");
    assert_eq!(
        snap_q.display_power_mode(),
        DisplayPowerMode::Quiescing,
        "[{ctx}]"
    );
    assert!(!snap_q.is_display_awake(), "[{ctx}]");

    b.stimulate(L1Stim::AccOn);
    let a_mode = recv_event_matching(&mut hal, Duration::from_secs(2), |ev| match ev {
        HalEvent::Power {
            display_power_mode: DisplayPowerMode::Awake,
            acc_on: true,
            ..
        } => Some(DisplayPowerMode::Awake),
        _ => None,
    });
    assert_eq!(a_mode, DisplayPowerMode::Awake, "[{ctx}]");
    assert_eq!(
        shm.read().display_power_mode(),
        DisplayPowerMode::Awake,
        "[{ctx}]"
    );
}

fn run_bt_pairing_edge_events_scenario(b: &mut dyn L1Backend) {
    let ctx = b.name();
    let (mut legacy_cli, _, _) = connect_hal(b.run_dir());
    let (mut optin_cli, _, _) = connect_hal(b.run_dir());

    send_cmd_expect(
        &mut legacy_cli,
        1,
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER | GUEST_CAP_BOOT_UI | GUEST_CAP_EXTENDED_TELEMETRY,
        },
        AckStatus::Ok,
    );
    send_cmd_expect(
        &mut optin_cli,
        2,
        HalCommand::GuestReady {
            caps: GUEST_CAP_BT_PAIRING_EVENTS,
        },
        AckStatus::Ok,
    );

    // 1. Cold-boot / idle existing bond hydration emits zero BtDeviceBonded / BtPairingEnded.
    b.stimulate(L1Stim::BtColdBootHydrate(vec![BluetoothDevice {
        address: "11:22:33:44:55:66".to_string(),
        name: "Existing Phone".to_string(),
        connected: false,
        connecting: false,
    }]));
    let idle_optin = drain_events_for(&mut optin_cli, Duration::from_millis(60));
    assert!(
        !idle_optin.iter().any(|e| matches!(
            e,
            HalEvent::BtDeviceBonded { .. } | HalEvent::BtPairingEnded { .. }
        )),
        "[{ctx}] cold-boot existing bond must NOT emit pairing edge events: {idle_optin:?}"
    );

    // 2. Active pairing + newly bonded device -> opt-in gets BtDeviceBonded immediately, then
    //    closing the window emits BtPairingEnded(Bonded); legacy client NEVER receives 0x0023 / 0x0024.
    send_cmd_expect(&mut optin_cli, 3, HalCommand::BtStartPairing, AckStatus::Ok);
    b.stimulate(L1Stim::BtDevices(vec![
        BluetoothDevice {
            address: "11:22:33:44:55:66".to_string(),
            name: "Existing Phone".to_string(),
            connected: false,
            connecting: false,
        },
        BluetoothDevice {
            address: "AA:BB:CC:DD:EE:FF".to_string(),
            name: "Driver Phone".to_string(),
            connected: true,
            connecting: false,
        },
    ]));
    let bonded = recv_event_matching(&mut optin_cli, Duration::from_secs(2), |ev| match ev {
        HalEvent::BtDeviceBonded {
            mac,
            name,
            connected,
            repaired,
        } => Some((mac.clone(), name.clone(), *connected, *repaired)),
        _ => None,
    });
    assert_eq!(
        bonded,
        (
            "AA:BB:CC:DD:EE:FF".to_string(),
            "Driver Phone".to_string(),
            true,
            false
        ),
        "[{ctx}]"
    );
    send_cmd_expect(
        &mut optin_cli,
        31,
        HalCommand::BtCancelPairing,
        AckStatus::Ok,
    );
    let ended_bond = recv_event_matching(&mut optin_cli, Duration::from_secs(2), |ev| match ev {
        HalEvent::BtPairingEnded { reason } => Some(*reason),
        _ => None,
    });
    assert_eq!(ended_bond, BtPairingEndReason::Bonded, "[{ctx}]");

    // 3. Cancel pairing -> opt-in gets BtPairingEnded(Cancelled).
    send_cmd_expect(&mut optin_cli, 4, HalCommand::BtStartPairing, AckStatus::Ok);
    send_cmd_expect(
        &mut optin_cli,
        5,
        HalCommand::BtCancelPairing,
        AckStatus::Ok,
    );
    let ended_cancel = recv_event_matching(&mut optin_cli, Duration::from_secs(2), |ev| match ev {
        HalEvent::BtPairingEnded { reason } => Some(*reason),
        _ => None,
    });
    assert_eq!(ended_cancel, BtPairingEndReason::Cancelled, "[{ctx}]");

    // 4. Timeout pairing window (120 s) -> opt-in gets BtPairingEnded(TimedOut).
    send_cmd_expect(&mut optin_cli, 6, HalCommand::BtStartPairing, AckStatus::Ok);
    b.advance_ms(121_000);
    let ended_timeout =
        recv_event_matching(&mut optin_cli, Duration::from_secs(2), |ev| match ev {
            HalEvent::BtPairingEnded { reason } => Some(*reason),
            _ => None,
        });
    assert_eq!(ended_timeout, BtPairingEndReason::TimedOut, "[{ctx}]");

    // Legacy client saw zero 0x0023 / 0x0024 across the entire session.
    let legacy_events = drain_events_for(&mut legacy_cli, Duration::from_millis(60));
    assert!(
        !legacy_events.iter().any(|e| matches!(
            e,
            HalEvent::BtDeviceBonded { .. } | HalEvent::BtPairingEnded { .. }
        )),
        "[{ctx}] legacy client must NEVER receive gated BT edge events: {legacy_events:?}"
    );
}

#[test]
fn dual_backend_display_power_mode_conformance() {
    let mut mzdd = RealMzddL1Backend::start(true, false, false);
    run_display_power_mode_scenario(&mut mzdd);
    drop(mzdd);

    let mut vm = MzdVmL1Backend::start();
    run_display_power_mode_scenario(&mut vm);
}

#[test]
fn dual_backend_bt_pairing_edge_events_gating_conformance() {
    let mut mzdd = RealMzddL1Backend::start(true, false, false);
    run_bt_pairing_edge_events_scenario(&mut mzdd);
    drop(mzdd);

    let mut vm = MzdVmL1Backend::start();
    run_bt_pairing_edge_events_scenario(&mut vm);
}

#[test]
fn mzdd_display_power_mode_absorbs_crank_ride_through_and_prewake_stealth_dark() {
    // 1. StealthDark pre-wake boots dark until ACC rises.
    let mut prewake = RealMzddL1Backend::start(false, true, false);
    let shm_p = StateShmReader::open(&endpoint_path(prewake.run_dir(), STATE_SHM_FILE)).unwrap();
    assert_eq!(
        shm_p.read().display_power_mode(),
        DisplayPowerMode::StealthDark
    );
    prewake.push(MzddStim::GpioAcc(true));
    assert_eq!(shm_p.read().display_power_mode(), DisplayPowerMode::Awake);
    drop(prewake);

    // 2. Starter-crank < 3 s ACC dropout stays Awake in both state.shm and EvtPower.
    let mut mzdd = RealMzddL1Backend::start(true, false, false);
    let shm = StateShmReader::open(&endpoint_path(mzdd.run_dir(), STATE_SHM_FILE)).unwrap();
    let (mut hal, _, _) = connect_hal(mzdd.run_dir());

    mzdd.push(MzddStim::GpioAcc(false));
    let crank_ev = recv_event_matching(&mut hal, Duration::from_secs(2), |ev| match ev {
        HalEvent::Power {
            power_phase: PowerPhase::AccOffDebounce,
            display_power_mode,
            ..
        } => Some(*display_power_mode),
        _ => None,
    });
    assert_eq!(crank_ev, DisplayPowerMode::Awake);
    let snap_crank = shm.read();
    assert_eq!(snap_crank.power_phase, PowerPhase::AccOffDebounce as u8);
    assert_eq!(snap_crank.display_power_mode(), DisplayPowerMode::Awake);
    assert!(snap_crank.is_display_awake());

    // Advancing past debounce flips atomically to Quiescing.
    mzdd.advance_ms(ACC_OFF_DEBOUNCE_MS);
    let q_ev = recv_event_matching(&mut hal, Duration::from_secs(2), |ev| match ev {
        HalEvent::Power {
            power_phase: PowerPhase::Quiescing,
            display_power_mode,
            ..
        } => Some(*display_power_mode),
        _ => None,
    });
    assert_eq!(q_ev, DisplayPowerMode::Quiescing);
    assert_eq!(shm.read().display_power_mode(), DisplayPowerMode::Quiescing);
}

#[test]
fn mzd_vm_door_lock_bounds_and_hud_brightness_normalization_conformance() {
    let vm = MzdVmL1Backend::start();
    let (mut vm_hal, vm_hello, _) = connect_hal(vm.run_dir());
    assert_eq!(
        vm_hello.setting_bounds(VehicleSettingKey::DoorLockMode),
        Some((0, 5))
    );
    for pct in [0u8, 25, 50, 75, 100] {
        send_cmd_expect(
            &mut vm_hal,
            10 + u32::from(pct),
            HalCommand::SetHudBrightness { percent: pct },
            AckStatus::Ok,
        );
        let got_step = recv_event_matching(&mut vm_hal, Duration::from_secs(1), |ev| match ev {
            HalEvent::VehicleSetting {
                key_id: VehicleSettingKey::HudBrightness,
                value: VehicleSettingValue::Int(step),
                ..
            } => Some(*step),
            _ => None,
        });
        assert_eq!(got_step, hud_brightness_pct_to_step(pct));
    }
}

#[test]
fn mzdd_dynamic_door_lock_trim_bounds_and_bcm_echo_guard_conformance() {
    // Real mzdd-core dynamically advertises DoorLockMode MT (0..=2) -> AT5 (0..=4) -> AT6 (0..=5)
    // and suppresses stale BCM RX flicker within the 450 ms per-key TX echo guard.
    let mut mzdd = RealMzddL1Backend::start(true, false, true);
    let (mut hal, _, _) = connect_hal(mzdd.run_dir());

    // MT trim (rbcm_mt_door_lock = 2 -> mode 1, bounds 0..=2)
    mzdd.push(MzddStim::BusEvent(HwBusEvent::VehicleSettingsRx(
        VehicleSettingsBusDelta {
            rbcm_mt_door_lock: Some(2),
            ssu_walk_away_lock: Some(1),
            ..VehicleSettingsBusDelta::default()
        },
    )));
    let h_mt = recv_hello_matching(&mut hal, Duration::from_secs(2), |h| {
        h.setting_bounds(VehicleSettingKey::DoorLockMode) == Some((0, 2))
    });
    assert_eq!(
        h_mt.setting_max_value(VehicleSettingKey::DoorLockMode),
        Some(2)
    );
    send_cmd_expect(
        &mut hal,
        20,
        HalCommand::SetVehicleSetting {
            key_id: VehicleSettingKey::DoorLockMode,
            key: String::new(),
            value: VehicleSettingValue::Int(3),
        },
        AckStatus::InvalidValue,
    );

    // AT5 trim (rbcm_at5_door_lock = 3 -> mode 2, bounds 0..=4)
    mzdd.push(MzddStim::BusEvent(HwBusEvent::VehicleSettingsRx(
        VehicleSettingsBusDelta {
            rbcm_at5_door_lock: Some(3),
            ..VehicleSettingsBusDelta::default()
        },
    )));
    let h_at5 = recv_hello_matching(&mut hal, Duration::from_secs(2), |h| {
        h.setting_bounds(VehicleSettingKey::DoorLockMode) == Some((0, 4))
    });
    assert_eq!(
        h_at5.setting_max_value(VehicleSettingKey::DoorLockMode),
        Some(4)
    );

    // AT6 trim (rbcm_at6_door_lock = 0x0A -> mode 5, bounds 0..=5)
    mzdd.push(MzddStim::BusEvent(HwBusEvent::VehicleSettingsRx(
        VehicleSettingsBusDelta {
            rbcm_at6_door_lock: Some(0x0A),
            ..VehicleSettingsBusDelta::default()
        },
    )));
    let h_at6 = recv_hello_matching(&mut hal, Duration::from_secs(2), |h| {
        h.setting_bounds(VehicleSettingKey::DoorLockMode) == Some((0, 5))
    });
    assert_eq!(
        h_at6.setting_max_value(VehicleSettingKey::DoorLockMode),
        Some(5)
    );

    // 450 ms BCM TX echo guard: write WalkAwayLock=true, immediately inject stale RX false -> suppressed;
    // advance >= SETTING_TX_SETTLE_MS and inject RX false -> accepted.
    send_cmd_expect(
        &mut hal,
        30,
        HalCommand::SetVehicleSetting {
            key_id: VehicleSettingKey::WalkAwayLock,
            key: String::new(),
            value: VehicleSettingValue::Bool(true),
        },
        AckStatus::Ok,
    );
    let _ = drain_events_for(&mut hal, Duration::from_millis(40));

    mzdd.push(MzddStim::BusEvent(HwBusEvent::VehicleSettingsRx(
        VehicleSettingsBusDelta {
            ssu_walk_away_lock: Some(1), // wire 1 = false (stale echo)
            ..VehicleSettingsBusDelta::default()
        },
    )));
    let during_guard = drain_events_for(&mut hal, Duration::from_millis(40));
    assert!(
        !during_guard.iter().any(|ev| matches!(
            ev,
            HalEvent::VehicleSetting {
                key_id: VehicleSettingKey::WalkAwayLock,
                value: VehicleSettingValue::Bool(false),
                ..
            }
        )),
        "stale BCM RX inside 450 ms TX echo guard must be suppressed: {during_guard:?}"
    );

    mzdd.advance_ms(SETTING_TX_SETTLE_MS + 10);
    mzdd.push(MzddStim::BusEvent(HwBusEvent::VehicleSettingsRx(
        VehicleSettingsBusDelta {
            ssu_walk_away_lock: Some(1), // wire 1 = false after guard expires
            ..VehicleSettingsBusDelta::default()
        },
    )));
    let after_guard = recv_event_matching(&mut hal, Duration::from_secs(2), |ev| match ev {
        HalEvent::VehicleSetting {
            key_id: VehicleSettingKey::WalkAwayLock,
            value: VehicleSettingValue::Bool(v),
            ..
        } => Some(*v),
        _ => None,
    });
    assert!(!after_guard);
}
