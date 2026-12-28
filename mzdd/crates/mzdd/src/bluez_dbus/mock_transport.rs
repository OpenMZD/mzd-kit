// SPDX-License-Identifier: GPL-3.0-or-later
//! In-memory mock BlueZ 5 D-Bus transport for deterministic unit testing of [`BluezDbusClient`].

use super::super::transport::DbusTransport;
use super::super::wire::{
    decode_message, encode_message, peek_message_len, DbusMessage, DbusValue,
};
use super::super::{
    device_object_path, mac_from_device_path, BluezDeviceInfo, DbusError, BLUEZ_AGENT_PATH,
    BLUEZ_IFACE_ADAPTER, BLUEZ_IFACE_AGENT, BLUEZ_IFACE_AGENT_MGR, BLUEZ_IFACE_DEVICE,
    BLUEZ_SERVICE, DBUS_IFACE_OBJMGR, DBUS_IFACE_PROPS, DBUS_SERVICE, MSG_METHOD_CALL,
    MSG_METHOD_RETURN, MSG_SIGNAL,
};
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::time::Duration;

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

pub(super) fn dev_info(mac: &str, name: &str, paired: bool, trusted: bool) -> BluezDeviceInfo {
    BluezDeviceInfo {
        path: device_object_path("/org/bluez/hci0", mac).unwrap(),
        address: mac.into(),
        name: name.into(),
        paired,
        bonded: paired,
        trusted,
        connected: false,
    }
}

pub(super) struct MockAdapterProps {
    pub(super) powered: bool,
    pub(super) alias: String,
    pub(super) discoverable: bool,
    pub(super) discoverable_timeout: u32,
    pub(super) pairable: bool,
    pub(super) pairable_timeout: u32,
}

impl Default for MockAdapterProps {
    fn default() -> Self {
        Self {
            powered: false,
            alias: "BlueZ 5.66".into(),
            discoverable: false,
            discoverable_timeout: 180,
            pairable: true,
            pairable_timeout: 0,
        }
    }
}

#[derive(Default)]
pub(super) struct MockFaultConfig {
    pub(super) no_adapter: bool,
    pub(super) fail_powered_busy_times: u32,
    pub(super) fail_pairable_times: u32,
    pub(super) fail_discoverable_times: u32,
    pub(super) fail_connect: bool,
    pub(super) connect_already_connected: bool,
}

#[derive(Default)]
pub(super) struct MockSessionState {
    pub(super) sasl_done: bool,
    pub(super) disconnected: bool,
    pub(super) discovering: bool,
}

pub(crate) struct MockDbusTransport {
    in_buf: Vec<u8>,
    out_buf: VecDeque<u8>,
    next_serial: u32,
    pub(super) session: MockSessionState,
    pub(super) adapter: MockAdapterProps,
    pub(super) faults: MockFaultConfig,
    pub(super) agent: Option<(String, String)>,
    pub(super) default_agent: Option<String>,
    pub(super) devices: BTreeMap<String, BluezDeviceInfo>,
    pub(crate) bluez_absent: bool,
    pub(super) get_managed_objects_calls: u32,
    pub(super) agent_replies: Vec<u32>,
    pub(super) trust_set_calls: u32,
}

impl MockDbusTransport {
    pub(super) fn new(initial: Vec<BluezDeviceInfo>) -> Self {
        Self {
            in_buf: Vec::new(),
            out_buf: VecDeque::new(),
            next_serial: 100,
            session: MockSessionState::default(),
            adapter: MockAdapterProps::default(),
            faults: MockFaultConfig::default(),
            agent: None,
            default_agent: None,
            devices: initial.into_iter().map(|d| (d.path.clone(), d)).collect(),
            bluez_absent: false,
            get_managed_objects_calls: 0,
            agent_replies: Vec::new(),
            trust_set_calls: 0,
        }
    }

    fn alloc(&mut self) -> u32 {
        let s = self.next_serial;
        self.next_serial += 1;
        s
    }

    fn push(&mut self, msg: DbusMessage) {
        self.out_buf.extend(encode_message(&msg).unwrap());
    }

    fn reply(&mut self, rs: u32, err: Option<&str>, body: Vec<DbusValue>) {
        let s = self.alloc();
        self.push(DbusMessage::reply(
            s,
            rs,
            Some(":1.42".into()),
            err.map(str::to_string),
            body,
        ));
    }

    pub(super) fn emit_signal(
        &mut self,
        path: &str,
        iface: &str,
        member: &str,
        body: Vec<DbusValue>,
    ) {
        let s = self.alloc();
        self.push(DbusMessage {
            msg_type: MSG_SIGNAL,
            serial: s,
            path: Some(path.into()),
            interface: Some(iface.into()),
            member: Some(member.into()),
            body,
            ..DbusMessage::default()
        });
    }

    pub(super) fn invoke_agent(&mut self, member: &str, body: Vec<DbusValue>) -> u32 {
        let s = self.alloc();
        self.push(DbusMessage::call(
            s,
            ":1.42",
            BLUEZ_AGENT_PATH,
            BLUEZ_IFACE_AGENT,
            member,
            body,
        ));
        s
    }

    fn managed_objects(&self) -> DbusValue {
        if self.faults.no_adapter {
            return DbusValue::Dict("o".into(), "a{sa{sv}}".into(), vec![]);
        }
        let mut objs = vec![obj_entry(
            "/org/bluez/hci0",
            BLUEZ_IFACE_ADAPTER,
            vec![
                pv("Address", DbusValue::String("02:00:00:00:00:01".into())),
                pv("Alias", DbusValue::String(self.adapter.alias.clone())),
                pv("Powered", DbusValue::Bool(self.adapter.powered)),
                pv("Discoverable", DbusValue::Bool(self.adapter.discoverable)),
                pv("Pairable", DbusValue::Bool(self.adapter.pairable)),
                pv("UUIDs", DbusValue::Array("s".into(), vec![])),
            ],
        )];
        for d in self.devices.values() {
            objs.push(obj_entry(
                &d.path,
                BLUEZ_IFACE_DEVICE,
                vec![
                    pv("Address", DbusValue::String(d.address.clone())),
                    pv("Name", DbusValue::String(d.name.clone())),
                    pv("Paired", DbusValue::Bool(d.paired)),
                    pv("Trusted", DbusValue::Bool(d.trusted)),
                    pv("Connected", DbusValue::Bool(d.connected)),
                ],
            ));
        }
        DbusValue::Dict("o".into(), "a{sa{sv}}".into(), objs)
    }

    fn process(&mut self) {
        while let Ok(Some(total)) = peek_message_len(&self.in_buf) {
            let frame: Vec<u8> = self.in_buf.drain(..total).collect();
            let msg = decode_message(&frame).expect("valid client dbus frame");
            if msg.msg_type == MSG_METHOD_RETURN {
                if let Some(rs) = msg.reply_serial {
                    self.agent_replies.push(rs);
                }
                continue;
            }
            if msg.msg_type == MSG_METHOD_CALL {
                self.handle_method_call(msg);
            }
        }
    }

    fn handle_method_call(&mut self, msg: DbusMessage) {
        let iface = msg.interface.as_deref().unwrap_or("");
        let member = msg.member.as_deref().unwrap_or("");
        let path = msg.path.as_deref().unwrap_or("");
        match (iface, member) {
            (DBUS_SERVICE, "Hello") => {
                self.reply(msg.serial, None, vec![DbusValue::String(":1.42".into())]);
            }
            (DBUS_SERVICE, "AddMatch") => self.reply(msg.serial, None, vec![]),
            (DBUS_SERVICE, "NameHasOwner") => {
                let name = msg.body.first().and_then(DbusValue::as_str).unwrap_or("");
                let owned = name == BLUEZ_SERVICE && !self.bluez_absent;
                self.reply(msg.serial, None, vec![DbusValue::Bool(owned)]);
            }
            (DBUS_IFACE_OBJMGR, "GetManagedObjects") => {
                self.get_managed_objects_calls += 1;
                let o = self.managed_objects();
                self.reply(msg.serial, None, vec![o]);
            }
            (BLUEZ_IFACE_AGENT_MGR, "RegisterAgent") => {
                self.agent = Some((
                    msg.body[0].as_str().unwrap().into(),
                    msg.body[1].as_str().unwrap().into(),
                ));
                self.reply(msg.serial, None, vec![]);
            }
            (BLUEZ_IFACE_AGENT_MGR, "RequestDefaultAgent") => {
                self.default_agent = msg.body[0].as_str().map(str::to_string);
                self.reply(msg.serial, None, vec![]);
            }
            (DBUS_IFACE_PROPS, "Set") => self.handle_props_set(msg.serial, path, &msg.body),
            (BLUEZ_IFACE_ADAPTER, "StartDiscovery") => {
                self.session.discovering = true;
                self.reply(msg.serial, None, vec![]);
            }
            (BLUEZ_IFACE_ADAPTER, "StopDiscovery") => {
                self.session.discovering = false;
                self.reply(msg.serial, None, vec![]);
            }
            (BLUEZ_IFACE_ADAPTER, "RemoveDevice") => {
                let target = msg.body[0].as_str().unwrap().to_string();
                self.devices.remove(&target);
                self.reply(msg.serial, None, vec![]);
                self.emit_signal(
                    "/",
                    DBUS_IFACE_OBJMGR,
                    "InterfacesRemoved",
                    vec![
                        DbusValue::ObjectPath(target),
                        DbusValue::Array(
                            "s".into(),
                            vec![DbusValue::String(BLUEZ_IFACE_DEVICE.into())],
                        ),
                    ],
                );
            }
            (BLUEZ_IFACE_DEVICE, "Connect") | (BLUEZ_IFACE_DEVICE, "Disconnect") => {
                self.handle_device_connection(msg.serial, path, member == "Connect");
            }
            (BLUEZ_IFACE_DEVICE, "Pair") => {
                if let Some(d) = self.devices.get_mut(path) {
                    d.paired = true;
                }
                self.reply(msg.serial, None, vec![]);
            }
            _ => self.reply(
                msg.serial,
                Some("org.freedesktop.DBus.Error.UnknownMethod"),
                vec![DbusValue::String(member.into())],
            ),
        }
    }

    fn handle_props_set(&mut self, serial: u32, path: &str, body: &[DbusValue]) {
        let ti = body[0].as_str().unwrap_or("");
        let prop = body[1].as_str().unwrap_or("");
        let val = &body[2];
        if ti == BLUEZ_IFACE_ADAPTER {
            if !self.apply_mock_adapter_set(serial, prop, val) {
                return;
            }
        } else if ti == BLUEZ_IFACE_DEVICE && prop == "Trusted" {
            let val_b = val.as_bool().unwrap();
            self.trust_set_calls += 1;
            if let Some(d) = self.devices.get_mut(path) {
                d.trusted = val_b;
            } else {
                self.devices.insert(
                    path.into(),
                    BluezDeviceInfo {
                        path: path.into(),
                        address: mac_from_device_path(path).unwrap_or_default(),
                        name: "Bluetooth Device".into(),
                        paired: false,
                        bonded: true,
                        trusted: val_b,
                        connected: false,
                    },
                );
            }
        }
        self.reply(serial, None, vec![]);
    }

    fn apply_mock_adapter_set(&mut self, serial: u32, prop: &str, val: &DbusValue) -> bool {
        match prop {
            "Powered" => {
                let want = val.as_bool().unwrap();
                if want && self.faults.fail_powered_busy_times > 0 {
                    self.faults.fail_powered_busy_times -= 1;
                    self.reply(
                        serial,
                        Some("org.bluez.Error.Busy"),
                        vec![DbusValue::String(String::new())],
                    );
                    return false;
                }
                self.adapter.powered = want;
            }
            "Alias" => self.adapter.alias = val.as_str().unwrap().into(),
            "Pairable" => {
                let want = val.as_bool().unwrap();
                if want && self.faults.fail_pairable_times > 0 {
                    self.faults.fail_pairable_times -= 1;
                    self.reply(
                        serial,
                        Some("org.bluez.Error.Busy"),
                        vec![DbusValue::String("Adapter busy".into())],
                    );
                    return false;
                }
                self.adapter.pairable = want;
            }
            "PairableTimeout" => self.adapter.pairable_timeout = val.as_u32().unwrap(),
            "DiscoverableTimeout" => self.adapter.discoverable_timeout = val.as_u32().unwrap(),
            "Discoverable" => {
                let want = val.as_bool().unwrap();
                if want && self.faults.fail_discoverable_times > 0 {
                    self.faults.fail_discoverable_times -= 1;
                    self.reply(
                        serial,
                        Some("org.bluez.Error.Failed"),
                        vec![DbusValue::String("Invalid Parameters (0x0d)".into())],
                    );
                    return false;
                }
                self.adapter.discoverable = want;
            }
            _ => {}
        }
        true
    }

    fn handle_device_connection(&mut self, serial: u32, path: &str, conn: bool) {
        if conn && self.faults.connect_already_connected {
            self.reply(
                serial,
                Some("org.bluez.Error.AlreadyConnected"),
                vec![DbusValue::String("Already Connected".into())],
            );
            return;
        }
        if conn && self.faults.fail_connect {
            self.reply(
                serial,
                Some("org.bluez.Error.Failed"),
                vec![DbusValue::String("Host is down".into())],
            );
            return;
        }
        if let Some(d) = self.devices.get_mut(path) {
            d.connected = conn;
        }
        self.reply(serial, None, vec![]);
        self.emit_signal(
            path,
            DBUS_IFACE_PROPS,
            "PropertiesChanged",
            vec![
                DbusValue::String(BLUEZ_IFACE_DEVICE.into()),
                dict_sv(vec![pv("Connected", DbusValue::Bool(conn))]),
                DbusValue::Array("s".into(), vec![]),
            ],
        );
    }
}

impl DbusTransport for MockDbusTransport {
    fn write_all_bytes(&mut self, data: &[u8]) -> Result<(), DbusError> {
        if self.session.disconnected {
            return Err(DbusError::Disconnected);
        }
        self.in_buf.extend_from_slice(data);
        if !self.session.sasl_done {
            while let Some(pos) = self.in_buf.windows(2).position(|w| w == b"\r\n") {
                let line = String::from_utf8_lossy(&self.in_buf[..pos]).to_string();
                self.in_buf.drain(..pos + 2);
                if line.contains("AUTH EXTERNAL") {
                    self.out_buf
                        .extend(b"OK 0123456789abcdef0123456789abcdef\r\n");
                } else if line == "BEGIN" {
                    self.session.sasl_done = true;
                    break;
                }
            }
        }
        if self.session.sasl_done {
            self.process();
        }
        Ok(())
    }

    fn read_nonblocking(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.out_buf.is_empty() {
            return if self.session.disconnected {
                Ok(0)
            } else {
                Err(io::Error::new(io::ErrorKind::WouldBlock, "empty"))
            };
        }
        let n = buf.len().min(self.out_buf.len());
        for slot in &mut buf[..n] {
            *slot = self.out_buf.pop_front().unwrap();
        }
        Ok(n)
    }

    fn read_blocking_timeout(&mut self, buf: &mut [u8], _: Duration) -> io::Result<usize> {
        self.read_nonblocking(buf)
    }
}
