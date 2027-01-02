// SPDX-License-Identifier: GPL-3.0-or-later
//! Live Linux `dbus-daemon` integration tests for [`BluezDbusClient`].

use super::super::transport::{sasl_auth_external, UnixDbusTransport};
use super::super::wire::{
    decode_message, encode_message, peek_message_len, DbusMessage, DbusValue, WireWriter,
};
use super::super::{
    BluezDbusClient, BluezDbusEvent, DbusError, BLUEZ_IFACE_ADAPTER, BLUEZ_IFACE_AGENT_MGR,
    BLUEZ_IFACE_DEVICE, BLUEZ_SERVICE, DBUS_IFACE_OBJMGR, DBUS_IFACE_PROPS, DBUS_PATH,
    DBUS_SERVICE, HDR_INTERFACE, HDR_MEMBER, HDR_PATH, HDR_SIGNATURE, MSG_METHOD_CALL, MSG_SIGNAL,
};
use super::{check_real_dbus_daemon_requirement, dict_sv, obj_entry, pv};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

struct TempDbusDaemon {
    child: Option<std::process::Child>,
    sock: PathBuf,
}

impl TempDbusDaemon {
    fn spawn(tag: &str) -> Self {
        let sock = std::env::temp_dir().join(format!("mzd_dbus_{tag}_{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let child = std::process::Command::new("/usr/bin/dbus-daemon")
            .args([
                "--session",
                &format!("--address=unix:path={}", sock.display()),
                "--nofork",
                "--nopidfile",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn dbus-daemon");
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Self {
            child: Some(child),
            sock,
        }
    }

    fn kill_now(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for TempDbusDaemon {
    fn drop(&mut self) {
        self.kill_now();
        let _ = std::fs::remove_file(&self.sock);
    }
}

fn require_or_skip_real_dbus_daemon() -> bool {
    let req = std::env::var("MZD_REQUIRE_REAL_DBUS_TEST").ok();
    match check_real_dbus_daemon_requirement(
        Path::new("/usr/bin/dbus-daemon").exists(),
        req.as_deref(),
    ) {
        Ok(true) => true,
        Ok(false) => {
            eprintln!(
                "SKIP: /usr/bin/dbus-daemon not installed (set MZD_REQUIRE_REAL_DBUS_TEST=1 to fail loud)"
            );
            false
        }
        Err(msg) => panic!("{msg}"),
    }
}

#[test]
fn dbus_live_daemon_wire_interop_when_installed() {
    if !require_or_skip_real_dbus_daemon() {
        return;
    }
    let mut daemon = TempDbusDaemon::spawn("wire");
    let transport =
        UnixDbusTransport::connect_path(&daemon.sock).expect("connect real dbus-daemon");
    let mut client = BluezDbusClient::from_transport(transport, unsafe { libc::geteuid() })
        .expect("SASL EXTERNAL + Hello + 5x AddMatch against real dbus-daemon");
    assert!(
        client.unique_name().starts_with(":1."),
        "unique={}",
        client.unique_name()
    );
    let names = client
        .call_sync(DBUS_SERVICE, DBUS_PATH, DBUS_SERVICE, "ListNames", vec![])
        .expect("ListNames against real dbus-daemon");
    assert!(names[0]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v.as_str() == Some(DBUS_SERVICE)));
    let err = client.refresh_managed_objects().unwrap_err();
    assert!(
        matches!(err, DbusError::Remote { .. }),
        "expected real D-Bus Remote error, got {err:?}"
    );
    daemon.kill_now();
    assert!(client.poll().unwrap_err().is_transport_fatal());
}

struct MockBluezServer {
    transport: UnixDbusTransport,
    serial: u32,
    rx: Vec<u8>,
    powered: bool,
    alias: String,
    discoverable: bool,
    pairable: bool,
    trusted: bool,
    trust_calls: u32,
}

impl MockBluezServer {
    fn connect_and_claim(sock: &Path, uid: u32) -> Self {
        let mut transport = UnixDbusTransport::connect_path(sock).expect("mock bluez connect");
        sasl_auth_external(&mut transport, uid).expect("mock bluez sasl");
        let mut srv = Self {
            transport,
            serial: 1,
            rx: Vec::new(),
            powered: true,
            alias: "BlueZ 5.66".to_string(),
            discoverable: false,
            pairable: true,
            trusted: false,
            trust_calls: 0,
        };
        let s = srv.next_serial();
        srv.send_msg(&DbusMessage::call(
            s,
            DBUS_SERVICE,
            DBUS_PATH,
            DBUS_SERVICE,
            "Hello",
            vec![],
        ));
        let _ = srv.read_one(Duration::from_secs(2)).expect("hello reply");

        let s = srv.next_serial();
        srv.send_msg(&DbusMessage::call(
            s,
            DBUS_SERVICE,
            DBUS_PATH,
            DBUS_SERVICE,
            "RequestName",
            vec![
                DbusValue::String(BLUEZ_SERVICE.into()),
                DbusValue::Uint32(0),
            ],
        ));
        loop {
            let m = srv.read_one(Duration::from_secs(2)).expect("reqname reply");
            if m.reply_serial == Some(s) {
                break;
            }
        }
        srv
    }

    fn next_serial(&mut self) -> u32 {
        let s = self.serial;
        self.serial += 1;
        s
    }

    fn send_msg(&mut self, msg: &DbusMessage) {
        let bytes = encode_message(msg).expect("encode");
        self.transport.write_all_bytes(&bytes).expect("write");
    }

    fn read_one(&mut self, timeout: Duration) -> Option<DbusMessage> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(Some(len)) = peek_message_len(&self.rx) {
                let frame: Vec<u8> = self.rx.drain(..len).collect();
                return Some(decode_message(&frame).expect("decode server rx"));
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return None;
            }
            let mut tmp = [0u8; 4096];
            match self.transport.read_blocking_timeout(&mut tmp, rem) {
                Ok(0) => return None,
                Ok(n) => self.rx.extend_from_slice(&tmp[..n]),
                Err(_) => return None,
            }
        }
    }

    fn emit_realistic_device_interfaces_added(&mut self, dev_path: &str) {
        // Realistic BlueZ 5.66 InterfacesAdded with empty Introspectable & Properties dicts
        // plus full Device1 property types (`u`, `n`, `as`, `a{qv}`, `ay`, `s`).
        let mut body_w = WireWriter::new();
        body_w.str(dev_path);
        body_w
            .len_prefixed(8, |w| {
                w.pad(8);
                w.str("org.freedesktop.DBus.Introspectable");
                w.len_prefixed(8, |_| Ok(()))?;
                w.pad(8);
                w.str(BLUEZ_IFACE_DEVICE);
                w.len_prefixed(8, |dw| {
                    for (k, v) in [
                        ("Address", "02:00:00:00:00:17"),
                        ("Name", "Test Phone"),
                        ("Alias", "Test Phone"),
                    ] {
                        dw.pad(8);
                        dw.str(k);
                        dw.sig("s");
                        dw.str(v);
                    }
                    dw.pad(8);
                    dw.str("Class");
                    dw.sig("u");
                    dw.u32(0x7a020c);
                    dw.pad(8);
                    dw.str("RSSI");
                    dw.sig("n");
                    dw.pad(2);
                    dw.buf.extend_from_slice(&(-52i16).to_le_bytes());
                    for (k, v) in [
                        ("Paired", 0u32),
                        ("Bonded", 0),
                        ("Trusted", 0),
                        ("Connected", 1),
                    ] {
                        dw.pad(8);
                        dw.str(k);
                        dw.sig("b");
                        dw.u32(v);
                    }
                    dw.pad(8);
                    dw.str("UUIDs");
                    dw.sig("as");
                    dw.value(&DbusValue::Array(
                        "s".into(),
                        vec![DbusValue::String(
                            "0000110e-0000-1000-8000-00805f9b34fb".into(),
                        )],
                    ))?;
                    dw.pad(8);
                    dw.str("ManufacturerData");
                    dw.sig("a{qv}");
                    dw.len_prefixed(8, |mw| {
                        mw.pad(8);
                        mw.buf.extend_from_slice(&0x004cu16.to_le_bytes());
                        mw.sig("ay");
                        mw.len_prefixed(1, |ay| {
                            ay.buf.extend_from_slice(&[0x01, 0x02, 0x03]);
                            Ok(())
                        })
                    })?;
                    dw.pad(8);
                    dw.str("AdvertisingFlags");
                    dw.sig("ay");
                    dw.len_prefixed(1, |ay| {
                        ay.buf.push(0x1a);
                        Ok(())
                    })?;
                    dw.pad(8);
                    dw.str("Modalias");
                    dw.sig("s");
                    dw.str("bluetooth:v004Cp7609d1910");
                    Ok(())
                })?;
                w.pad(8);
                w.str(DBUS_IFACE_PROPS);
                w.len_prefixed(8, |_| Ok(()))
            })
            .unwrap();
        let s1 = self.next_serial();
        let mut hdr_w = WireWriter::new();
        hdr_w.buf.extend_from_slice(&[b'l', MSG_SIGNAL, 0, 1]);
        hdr_w.u32(body_w.buf.len() as u32);
        hdr_w.u32(s1);
        hdr_w
            .len_prefixed(8, |w| {
                w.hdr(HDR_PATH, &DbusValue::ObjectPath("/".into()))?;
                w.hdr(HDR_INTERFACE, &DbusValue::String(DBUS_IFACE_OBJMGR.into()))?;
                w.hdr(HDR_MEMBER, &DbusValue::String("InterfacesAdded".into()))?;
                w.hdr(HDR_SIGNATURE, &DbusValue::Signature("oa{sa{sv}}".into()))?;
                Ok(())
            })
            .unwrap();
        hdr_w.pad(8);
        hdr_w.buf.extend_from_slice(&body_w.buf);
        self.transport.write_all_bytes(&hdr_w.buf).unwrap();
    }

    fn emit_device_bool_prop(&mut self, dev_path: &str, prop: &str, val: bool) {
        let s = self.next_serial();
        self.send_msg(&DbusMessage {
            msg_type: MSG_SIGNAL,
            serial: s,
            path: Some(dev_path.into()),
            interface: Some(DBUS_IFACE_PROPS.into()),
            member: Some("PropertiesChanged".into()),
            body: vec![
                DbusValue::String(BLUEZ_IFACE_DEVICE.into()),
                dict_sv(vec![pv(prop, DbusValue::Bool(val))]),
                DbusValue::Array("s".into(), vec![]),
            ],
            ..DbusMessage::default()
        });
    }

    fn handle_method_call(&mut self, m: DbusMessage) {
        let iface = m.interface.as_deref().unwrap_or("");
        let member = m.member.as_deref().unwrap_or("");
        let s = self.next_serial();
        match (iface, member) {
            (DBUS_IFACE_OBJMGR, "GetManagedObjects") => {
                let objs = DbusValue::Dict(
                    "o".into(),
                    "a{sa{sv}}".into(),
                    vec![obj_entry(
                        "/org/bluez/hci0",
                        BLUEZ_IFACE_ADAPTER,
                        vec![
                            pv("Address", DbusValue::String("02:00:00:00:00:01".into())),
                            pv("Alias", DbusValue::String(self.alias.clone())),
                            pv("Powered", DbusValue::Bool(self.powered)),
                            pv("Discoverable", DbusValue::Bool(self.discoverable)),
                            pv("Pairable", DbusValue::Bool(self.pairable)),
                        ],
                    )],
                );
                self.send_msg(&DbusMessage::reply(s, m.serial, m.sender, None, vec![objs]));
            }
            (BLUEZ_IFACE_AGENT_MGR, "RegisterAgent")
            | (BLUEZ_IFACE_AGENT_MGR, "RequestDefaultAgent") => {
                self.send_msg(&DbusMessage::reply(s, m.serial, m.sender, None, vec![]));
            }
            (DBUS_IFACE_PROPS, "Set") => {
                let ti = m.body[0].as_str().unwrap_or("");
                let prop = m.body[1].as_str().unwrap_or("");
                let val = &m.body[2];
                if ti == BLUEZ_IFACE_ADAPTER {
                    match prop {
                        "Powered" => self.powered = val.as_bool().unwrap_or(self.powered),
                        "Alias" => self.alias = val.as_str().unwrap_or(&self.alias).into(),
                        "Discoverable" => {
                            self.discoverable = val.as_bool().unwrap_or(self.discoverable);
                        }
                        "Pairable" => self.pairable = val.as_bool().unwrap_or(self.pairable),
                        _ => {}
                    }
                } else if ti == BLUEZ_IFACE_DEVICE && prop == "Trusted" {
                    self.trusted = val.as_bool().unwrap_or(false);
                    self.trust_calls += 1;
                }
                self.send_msg(&DbusMessage::reply(s, m.serial, m.sender, None, vec![]));
            }
            _ => {
                self.send_msg(&DbusMessage::reply(
                    s,
                    m.serial,
                    m.sender,
                    Some("org.freedesktop.DBus.Error.UnknownMethod".into()),
                    vec![],
                ));
            }
        }
    }

    fn run_loop(
        mut self,
        stage_tx: &Sender<&'static str>,
        go_rx: &Receiver<&'static str>,
    ) -> MockBluezServerSummary {
        let dev_path = "/org/bluez/hci0/dev_02_00_00_00_00_17";
        stage_tx.send("owned").unwrap();
        loop {
            if let Ok(cmd) = go_rx.try_recv() {
                match cmd {
                    "emit_bonded" => {
                        self.emit_realistic_device_interfaces_added(dev_path);
                        // Exact BlueZ 5.66 `new_link_key_callback`: emits `Bonded=true` ONLY
                        // while withholding `Paired=true` behind `dev->pending_paired = true`.
                        self.emit_device_bool_prop(dev_path, "Bonded", true);
                        stage_tx.send("emitted_bonded").unwrap();
                    }
                    "emit_late_paired" => {
                        self.emit_device_bool_prop(dev_path, "Paired", true);
                        stage_tx.send("emitted_late_paired").unwrap();
                    }
                    "stop" => break,
                    _ => {}
                }
            }
            if let Some(m) = self.read_one(Duration::from_millis(10)) {
                if m.msg_type == MSG_METHOD_CALL {
                    self.handle_method_call(m);
                }
            }
        }
        MockBluezServerSummary {
            trusted: self.trusted,
            trust_calls: self.trust_calls,
            discoverable: self.discoverable,
            pairable: self.pairable,
        }
    }
}

struct MockBluezServerSummary {
    trusted: bool,
    trust_calls: u32,
    discoverable: bool,
    pairable: bool,
}

#[test]
fn dbus_two_client_boot_order_bonded_and_paired_handoff() {
    if !require_or_skip_real_dbus_daemon() {
        return;
    }
    let daemon = TempDbusDaemon::spawn("two_client");

    // 1. Client 1 (BluezDbusClient) connects FIRST — BEFORE `org.bluez` exists — and probes
    //    GetManagedObjects twice while bluetoothd is still starting (exact CMU boot order).
    let uid = unsafe { libc::geteuid() };
    let t1 = UnixDbusTransport::connect_path(&daemon.sock).expect("client1 connect");
    let mut client = BluezDbusClient::from_transport(t1, uid).expect("client1 init");
    for _ in 0..2 {
        assert!(matches!(
            client.refresh_managed_objects(),
            Err(DbusError::Remote { .. })
        ));
    }

    // 2. Client 2 (mock BlueZ 5.66) connects SECOND and claims `org.bluez`.
    let sock2 = daemon.sock.clone();
    let (stage_tx, stage_rx) = std::sync::mpsc::channel::<&'static str>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<&'static str>();

    let server_thread = std::thread::spawn(move || {
        let srv = MockBluezServer::connect_and_claim(&sock2, uid);
        srv.run_loop(&stage_tx, &go_rx)
    });

    assert_eq!(
        stage_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        "owned"
    );
    let mut saw_online = false;
    for _ in 0..30 {
        let evs = client.poll().expect("poll owner");
        if evs.contains(&BluezDbusEvent::BluezOwnerChanged { online: true }) {
            saw_online = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(saw_online, "expected BluezOwnerChanged online=true");

    assert!(client
        .bootstrap_bluez("Mazda Greenlight")
        .expect("bootstrap"));
    let _ = client.poll().expect("poll after bootstrap");
    client
        .set_discoverable(true, 120)
        .expect("set_discoverable");
    let mut pairing_confirmed = false;
    for _ in 0..100 {
        let evs = client.poll().expect("poll after set_discoverable");
        if evs.contains(&BluezDbusEvent::AdapterStateChanged {
            discoverable: true,
            pairable: true,
        }) {
            pairing_confirmed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        pairing_confirmed,
        "expected async set_discoverable(true) to confirm over live dbus-daemon"
    );

    go_tx.send("emit_bonded").unwrap();
    assert_eq!(
        stage_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        "emitted_bonded"
    );

    let mut all_evs = Vec::new();
    for _ in 0..30 {
        all_evs.extend(client.poll().expect("poll bonded"));
        let has_dev = all_evs.iter().any(|e| {
            matches!(
                e,
                BluezDbusEvent::PairedDevicesChanged(devs)
                    if devs.iter().any(|d| d.address == "02:00:00:00:00:17")
            )
        });
        if has_dev {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    // Late `Paired=true` after reverse SDP must be a clean no-op.
    go_tx.send("emit_late_paired").unwrap();
    assert_eq!(
        stage_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        "emitted_late_paired"
    );
    let mut late_evs = Vec::new();
    for _ in 0..10 {
        late_evs.extend(client.poll().expect("poll late paired"));
        std::thread::sleep(Duration::from_millis(10));
    }

    go_tx.send("stop").unwrap();
    let summary = server_thread.join().unwrap();

    assert_eq!(client.paired_devices().len(), 1);
    assert_eq!(client.paired_devices()[0].address, "02:00:00:00:00:17");
    assert!(
        summary.trusted && summary.trust_calls == 1,
        "trusted={} calls={}",
        summary.trusted,
        summary.trust_calls
    );
    assert!(
        summary.discoverable && summary.pairable,
        "bare Bonded=true must keep pairing open until Guest cancels: discoverable={} pairable={}",
        summary.discoverable,
        summary.pairable
    );
    assert!(
        !all_evs.contains(&BluezDbusEvent::AdapterStateChanged {
            discoverable: false,
            pairable: false,
        }),
        "must not auto-close on bare Bonded=true: {all_evs:?}"
    );
    assert!(
        late_evs.is_empty(),
        "late Paired=true emitted duplicates: {late_evs:?}"
    );
}
