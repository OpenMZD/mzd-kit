// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure unit tests for BlueZ 5 D-Bus wire codec, `AdapterModeState` pairing reconciler,
//! signal/cache diffing, and headless `Agent1` callbacks (zero fake transport traits).

#[cfg(target_os = "linux")]
#[path = "live_dbus_tests.rs"]
mod live_dbus_tests;

use super::client::{BluezAdapterInfo, BluezState};
use super::mode::{ModeGoal, ModeStep};
use super::*;
use std::time::{Duration, Instant};

pub(super) fn pv(k: &str, v: DbusValue) -> (DbusValue, DbusValue) {
    (DbusValue::String(k.into()), DbusValue::Variant(Box::new(v)))
}

pub(super) fn dict_sv(e: Vec<(DbusValue, DbusValue)>) -> DbusValue {
    DbusValue::Dict("s".into(), "v".into(), e)
}

pub(super) fn obj_entry(
    path: &str,
    iface: &str,
    props: Vec<(DbusValue, DbusValue)>,
) -> (DbusValue, DbusValue) {
    (
        DbusValue::ObjectPath(path.into()),
        DbusValue::Dict(
            "s".into(),
            "a{sv}".into(),
            vec![(DbusValue::String(iface.into()), dict_sv(props))],
        ),
    )
}

#[cfg(target_os = "linux")]
pub(super) fn check_real_dbus_daemon_requirement(
    daemon_exists: bool,
    require_env: Option<&str>,
) -> Result<bool, &'static str> {
    if daemon_exists {
        return Ok(true);
    }
    if require_env.map(str::trim) == Some("1") {
        return Err(
            "MZD_REQUIRE_REAL_DBUS_TEST=1 is set, but /usr/bin/dbus-daemon is not installed",
        );
    }
    Ok(false)
}

fn state_with_adapter(powered: bool, discoverable: bool, pairable: bool) -> BluezState {
    let mut st = BluezState::new();
    st.adapter = Some(BluezAdapterInfo {
        path: "/org/bluez/hci0".into(),
        alias: "Mazda Greenlight".into(),
        powered,
        discoverable,
        pairable,
    });
    st
}

fn props_changed_signal(
    path: &str,
    iface: &str,
    props: Vec<(DbusValue, DbusValue)>,
) -> DbusMessage {
    DbusMessage {
        msg_type: MSG_SIGNAL,
        serial: 1,
        path: Some(path.into()),
        interface: Some(DBUS_IFACE_PROPS.into()),
        member: Some("PropertiesChanged".into()),
        body: vec![
            DbusValue::String(iface.into()),
            dict_sv(props),
            DbusValue::Array("s".into(), vec![]),
        ],
        ..DbusMessage::default()
    }
}

fn drive_step_ok(st: &mut BluezState, serial: u32, now: Instant) -> Option<ModeStep> {
    let (goal, step, _) = st.mode.ready_step(now)?;
    st.mode.set_in_flight(serial, step, goal, now);
    st.on_mode_call_reply(serial, Ok(()), now).unwrap();
    Some(step)
}

#[test]
fn dbus_wire_codec_roundtrips_nested_object_manager_and_empty_containers() {
    let msg = DbusMessage::reply(
        7,
        3,
        Some(":1.4".into()),
        None,
        vec![DbusValue::Dict(
            "o".into(),
            "a{sa{sv}}".into(),
            vec![obj_entry(
                "/org/bluez/hci0",
                BLUEZ_IFACE_ADAPTER,
                vec![
                    pv("EmptyBytes", DbusValue::Array("y".into(), vec![])),
                    pv("EmptyDict", DbusValue::Dict("q".into(), "v".into(), vec![])),
                    pv("Powered", DbusValue::Bool(true)),
                    pv("Class", DbusValue::Uint32(0x2c0408)),
                ],
            )],
        )],
    );
    let decoded = decode_message(&encode_message(&msg).unwrap()).unwrap();
    assert_eq!(
        (decoded.serial, decoded.reply_serial, decoded.body),
        (7, Some(3), msg.body)
    );
    assert_eq!(
        device_object_path("/org/bluez/hci0", "02:aa:bb:cc:dd:ee").as_deref(),
        Some("/org/bluez/hci0/dev_02_AA_BB_CC_DD_EE")
    );
    assert_eq!(device_object_path("/org/bluez/hci0", "not-a-mac"), None);
    assert_eq!(
        mac_from_device_path("/org/bluez/hci0/dev_02_11_22_33_44_55").as_deref(),
        Some("02:11:22:33:44:55")
    );
}

#[test]
fn mode_reconciler_enable_disable_slow_inflight_and_aba_generation() {
    let t0 = Instant::now();
    let mut st = state_with_adapter(true, false, false);

    // 1. EnablePairing walks all 5 Adapter1 steps in order and emits confirmed (true, true).
    st.mode.request_enable_pairing(120, t0);
    let mut steps = Vec::new();
    for s in 1..=10 {
        let Some(step) = drive_step_ok(&mut st, s, t0) else {
            break;
        };
        steps.push(step);
    }
    assert_eq!(
        steps,
        vec![
            ModeStep::PoweredOn,
            ModeStep::PairableTimeout(120),
            ModeStep::Pairable(true),
            ModeStep::DiscoverableTimeout(120),
            ModeStep::Discoverable(true),
        ]
    );
    assert_eq!(
        st.drain_events(),
        vec![BluezDbusEvent::AdapterStateChanged {
            discoverable: true,
            pairable: true,
        }]
    );

    // 2. Stale Discoverable=false during 1.5 s grace window is ignored; after grace it arms
    //    pending_clear_pairable when Pairable is still true.
    st.handle_signal(
        props_changed_signal(
            "/org/bluez/hci0",
            BLUEZ_IFACE_ADAPTER,
            vec![pv("Discoverable", DbusValue::Bool(false))],
        ),
        t0 + Duration::from_millis(500),
    );
    assert!(st.adapter.as_ref().unwrap().discoverable);
    assert!(!st.mode.pending_clear_pairable);

    st.handle_signal(
        props_changed_signal(
            "/org/bluez/hci0",
            BLUEZ_IFACE_ADAPTER,
            vec![pv("Discoverable", DbusValue::Bool(false))],
        ),
        t0 + Duration::from_millis(2_000),
    );
    assert!(!st.adapter.as_ref().unwrap().discoverable);
    assert!(st.mode.take_pending_clear_pairable());
    let _ = st.drain_events();

    // 3. CancelPairing mid-inflight supersedes slow EnablePairing via generation counter and
    //    keeps DisablePairing's full retry budget until dispatch.
    let t1 = t0 + Duration::from_secs(3);
    st.mode.request_enable_pairing(120, t1);
    let (g1, s1, _) = st.mode.ready_step(t1).unwrap();
    st.mode.set_in_flight(100, s1, g1, t1);
    // Duplicate identical EnablePairing while in flight is a no-op (no generation bump).
    let gen_before = st.mode.goal_gen;
    st.mode
        .request_enable_pairing(120, t1 + Duration::from_secs(2));
    assert_eq!(st.mode.goal_gen, gen_before);

    // CancelPairing bumps generation without discarding in-flight tracking; slow reply is
    // absorbed and DisablePairing runs next.
    st.mode.request_disable_pairing(true);
    assert_ne!(st.mode.goal_gen, gen_before);
    assert!(st.mode.ready_step(t1 + Duration::from_secs(5)).is_none());
    st.on_mode_call_reply(
        100,
        Err(DbusError::Remote {
            name: "org.bluez.Error.Busy".into(),
            message: "superseded".into(),
        }),
        t1 + Duration::from_secs(5),
    )
    .unwrap();
    assert!(st.drain_events().is_empty());

    // ABA: Start -> Cancel -> Start supersedes CancelPairing cleanly and reaches (true, true).
    let t2 = t1 + Duration::from_secs(6);
    let (gd, sd, _) = st.mode.ready_step(t2).unwrap();
    assert_eq!(sd, ModeStep::Pairable(false));
    st.mode.set_in_flight(101, sd, gd, t2);
    st.mode
        .request_enable_pairing(120, t2 + Duration::from_millis(50));
    st.on_mode_call_reply(101, Ok(()), t2 + Duration::from_millis(100))
        .unwrap();
    for s in 102..=110 {
        if drive_step_ok(&mut st, s, t2 + Duration::from_millis(100)).is_none() {
            break;
        }
    }
    assert!(st
        .drain_events()
        .contains(&BluezDbusEvent::AdapterStateChanged {
            discoverable: true,
            pairable: true,
        }));
}

#[test]
fn mode_reconciler_busy_retries_hung_timeout_and_powered_off_disable() {
    let t0 = Instant::now();
    let mut st = state_with_adapter(true, false, false);
    st.mode.request_enable_pairing(120, t0);

    // Walk to Discoverable(true) while verifying optional timeout errors are tolerated.
    for (serial, fail_opt) in [(1, false), (2, true), (3, false), (4, true)] {
        let (g, step, _) = st.mode.ready_step(t0).unwrap();
        st.mode.set_in_flight(serial, step, g, t0);
        let res = if fail_opt {
            Err(DbusError::Remote {
                name: "org.bluez.Error.NotSupported".into(),
                message: "timeout prop".into(),
            })
        } else {
            Ok(())
        };
        st.on_mode_call_reply(serial, res, t0).unwrap();
    }

    // Repeated Busy spanning > 5.12 s BR/EDR page succeeds on retry.
    let mut now = t0;
    for attempt in 0..14u32 {
        let (g, step, is_retry) = st.mode.ready_step(now).unwrap();
        assert_eq!(step, ModeStep::Discoverable(true));
        assert_eq!(is_retry, attempt > 0);
        st.mode.set_in_flight(200 + attempt, step, g, now);
        st.on_mode_call_reply(
            200 + attempt,
            Err(DbusError::Remote {
                name: "org.bluez.Error.Busy".into(),
                message: "page in progress".into(),
            }),
            now,
        )
        .unwrap();
        now += Duration::from_millis(DISCOVERABLE_RETRY_BACKOFF_MS);
    }
    assert_eq!(
        drive_step_ok(&mut st, 300, now),
        Some(ModeStep::Discoverable(true))
    );
    assert!(st
        .drain_events()
        .contains(&BluezDbusEvent::AdapterStateChanged {
            discoverable: true,
            pairable: true,
        }));

    // Hung 7 s timeout on Discoverable(true) emits DiscoverableFailed and queues silent
    // DisablePairing(notify_clear=false) so genuine fault is never wiped by PairingCleared.
    let t1 = now + Duration::from_secs(2);
    st.mode.request_enable_pairing(120, t1);
    for s in 301..=304 {
        drive_step_ok(&mut st, s, t1).unwrap();
    }
    let (g, step, _) = st.mode.ready_step(t1).unwrap();
    assert_eq!(step, ModeStep::Discoverable(true));
    st.mode.set_in_flight(305, step, g, t1);
    let t_timeout = t1 + Duration::from_millis(ADAPTER_MODE_CALL_TIMEOUT_MS);
    st.check_mode_timeout(t_timeout);
    let evs = st.drain_events();
    assert!(evs
        .iter()
        .any(|e| matches!(e, BluezDbusEvent::DiscoverableFailed(_))));
    assert_eq!(
        st.mode.goal,
        ModeGoal::DisablePairing {
            notify_clear: false
        }
    );
    for s in 306..=308 {
        if drive_step_ok(&mut st, s, t_timeout).is_none() {
            break;
        }
    }
    assert!(
        !st.drain_events().contains(&BluezDbusEvent::PairingCleared),
        "timeout cleanup must not emit PairingCleared"
    );

    // DisablePairing while Powered == false must NOT emit PairingCleared.
    st.adapter.as_mut().unwrap().powered = false;
    st.mode.request_disable_pairing(true);
    for s in 310..=312 {
        if drive_step_ok(&mut st, s, t_timeout).is_none() {
            break;
        }
    }
    assert!(
        !st.drain_events().contains(&BluezDbusEvent::PairingCleared),
        "powered-off DisablePairing must not emit PairingCleared"
    );
}

#[test]
fn signals_bonded_without_paired_agent_auth_and_adapter_owner_resets() {
    let t0 = Instant::now();
    let mut st = state_with_adapter(true, true, true);
    let dev_path = "/org/bluez/hci0/dev_02_00_00_00_00_17";

    // Non-/org/bluez signals are ignored completely.
    st.handle_signal(
        props_changed_signal(
            "/org/other/dev_02_00_00_00_00_99",
            BLUEZ_IFACE_DEVICE,
            vec![pv("Bonded", DbusValue::Bool(true))],
        ),
        t0,
    );
    assert!(st.drain_events().is_empty());

    // BlueZ 5.66 Bonded=true without Paired=true trusts device and emits PairedDevicesChanged;
    // late Paired=true is a clean no-op.
    st.handle_signal(
        props_changed_signal(
            dev_path,
            BLUEZ_IFACE_DEVICE,
            vec![
                pv("Address", DbusValue::String("02:00:00:00:00:17".into())),
                pv("Name", DbusValue::String("Driver iPhone".into())),
                pv("Bonded", DbusValue::Bool(true)),
                pv("Connected", DbusValue::Bool(true)),
            ],
        ),
        t0,
    );
    assert_eq!(
        st.pending_trust_paths.pop_front().as_deref(),
        Some(dev_path)
    );
    let evs = st.drain_events();
    assert!(evs.iter().any(|e| matches!(
        e,
        BluezDbusEvent::PairedDevicesChanged(devs) if devs.len() == 1 && devs[0].address == "02:00:00:00:00:17"
    )));
    assert!(evs.contains(&BluezDbusEvent::DeviceConnectedChanged {
        address: "02:00:00:00:00:17".into(),
        connected: true,
    }));
    st.handle_signal(
        props_changed_signal(
            dev_path,
            BLUEZ_IFACE_DEVICE,
            vec![pv("Paired", DbusValue::Bool(true))],
        ),
        t0,
    );
    assert!(st.drain_events().is_empty());

    // Headless Agent1 auto-accept queues trust + AgentAuthorized; Cancel emits AgentCancelled.
    let auth_call = DbusMessage::call(
        10,
        ":1.1",
        BLUEZ_AGENT_PATH,
        BLUEZ_IFACE_AGENT,
        "AuthorizeService",
        vec![
            DbusValue::ObjectPath(dev_path.into()),
            DbusValue::String("00000000-deca-fade-deca-deafdecacaff".into()),
        ],
    );
    assert_eq!(st.handle_agent_call_body(&auth_call), Some(vec![]));
    assert_eq!(
        st.pending_trust_paths.pop_front().as_deref(),
        Some(dev_path)
    );
    assert_eq!(
        st.drain_events(),
        vec![BluezDbusEvent::AgentAuthorized {
            device_path: dev_path.into(),
        }]
    );
    let cancel_call = DbusMessage::call(
        11,
        ":1.1",
        BLUEZ_AGENT_PATH,
        BLUEZ_IFACE_AGENT,
        "Cancel",
        vec![],
    );
    assert_eq!(st.handle_agent_call_body(&cancel_call), Some(vec![]));
    assert_eq!(st.drain_events(), vec![BluezDbusEvent::AgentCancelled]);

    // InterfacesRemoved(Adapter1) clears state and emits AdapterRemoved WITHOUT bogus empty
    // PairedDevicesChanged.
    st.handle_signal(
        DbusMessage {
            msg_type: MSG_SIGNAL,
            serial: 12,
            path: Some("/".into()),
            interface: Some(DBUS_IFACE_OBJMGR.into()),
            member: Some("InterfacesRemoved".into()),
            body: vec![
                DbusValue::ObjectPath("/org/bluez/hci0".into()),
                DbusValue::Array(
                    "s".into(),
                    vec![DbusValue::String(BLUEZ_IFACE_ADAPTER.into())],
                ),
            ],
            ..DbusMessage::default()
        },
        t0,
    );
    assert!(st.adapter.is_none());
    assert_eq!(st.drain_events(), vec![BluezDbusEvent::AdapterRemoved]);
}
