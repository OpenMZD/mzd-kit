// SPDX-License-Identifier: GPL-3.0-or-later
//! High-level BlueZ 5 D-Bus client: pure protocol/cache state, concrete Unix transport RPC
//! framing, and device commands.

use super::mode::AdapterModeState;
use super::transport::{sasl_auth_external, UnixDbusTransport};
use super::wire::{decode_message, encode_message, peek_message_len, DbusMessage, DbusValue};
use super::{
    device_object_path, is_valid_bt_mac, DbusError, BLUEZ_IFACE_ADAPTER, BLUEZ_IFACE_DEVICE,
    BLUEZ_SERVICE, DBUS_IFACE_PROPS, DBUS_PATH, DBUS_SERVICE, MSG_ERROR, MSG_METHOD_CALL,
    MSG_METHOD_RETURN,
};
use mzd_protocol::BluetoothDevice;
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::time::{Duration, Instant};

const SYNC_CALL_TIMEOUT: Duration = Duration::from_millis(1_500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BluezDeviceInfo {
    pub(crate) path: String,
    pub(crate) address: String,
    pub(crate) name: String,
    pub(crate) paired: bool,
    pub(crate) bonded: bool,
    pub(crate) trusted: bool,
    pub(crate) connected: bool,
}

impl BluezDeviceInfo {
    /// BlueZ 5.66 `new_link_key_callback()` (`src/adapter.c:8516`) immediately calls
    /// `device_set_bonded()` (emitting `PropertiesChanged("Bonded": true)`), whereas
    /// `device_set_paired()` (`src/device.c:5964`) withholds `PropertiesChanged("Paired": true)`
    /// behind `dev->pending_paired = true` until reverse SDP resolves — which stalls/fails when an
    /// iPhone switches immediately from iAP2 BT to Wireless CarPlay Wi-Fi. Every caller of
    /// `device_set_bonded()` in BlueZ 5.66 stores a persistent link key/LTK and marks the device
    /// paired, so `paired || bonded` is the authoritative paired state.
    #[inline]
    pub(crate) fn is_paired_or_bonded(&self) -> bool {
        self.paired || self.bonded
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BluezAdapterInfo {
    pub(crate) path: String,
    pub(crate) alias: String,
    pub(crate) powered: bool,
    pub(crate) discoverable: bool,
    pub(crate) pairable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BluezDbusEvent {
    AdapterAliasChanged(String),
    AdapterStateChanged {
        discoverable: bool,
        pairable: bool,
    },
    PairedDevicesChanged(Vec<BluetoothDevice>),
    DeviceConnectedChanged {
        address: String,
        connected: bool,
    },
    DeviceConnectFailed {
        address: String,
    },
    DiscoverableFailed(String),
    /// Explicit pairing disable (`set_discoverable(false, 0)`) succeeded cleanly on BlueZ,
    /// confirming the adapter is responsive and clearing any stale transient pairing fault.
    PairingCleared,
    AgentAuthorized {
        device_path: String,
    },
    AgentCancelled,
    BluezOwnerChanged {
        online: bool,
    },
    /// Active `org.bluez.Adapter1` disappeared (`InterfacesRemoved`) while `bluetoothd` stayed up.
    AdapterRemoved,
}

/// Pure, socket-free BlueZ 5 protocol cache, event differ, and Adapter1 mode state machine.
pub(super) struct BluezState {
    pub(super) adapter: Option<BluezAdapterInfo>,
    pub(super) devices: BTreeMap<String, BluezDeviceInfo>,
    pub(super) last_emitted_paired: Option<Vec<BluetoothDevice>>,
    pub(super) last_emitted_alias: Option<String>,
    pub(super) last_emitted_adapter_state: Option<(bool, bool)>,
    pub(super) pending_events: VecDeque<BluezDbusEvent>,
    pub(super) pending_trust_paths: VecDeque<String>,
    pub(super) pending_connects: BTreeMap<u32, String>,
    pub(super) mode: AdapterModeState,
}

impl BluezState {
    pub(super) fn new() -> Self {
        Self {
            adapter: None,
            devices: BTreeMap::new(),
            last_emitted_paired: None,
            last_emitted_alias: None,
            last_emitted_adapter_state: None,
            pending_events: VecDeque::new(),
            pending_trust_paths: VecDeque::new(),
            pending_connects: BTreeMap::new(),
            mode: AdapterModeState::new(),
        }
    }

    pub(super) fn adapter_path_or_err(&self) -> Result<String, DbusError> {
        self.adapter
            .as_ref()
            .map(|a| a.path.clone())
            .ok_or(DbusError::NoAdapter)
    }

    pub(super) fn paired_devices(&self) -> Vec<BluetoothDevice> {
        let mut out: Vec<BluetoothDevice> = self
            .devices
            .values()
            .filter(|d| d.is_paired_or_bonded() && is_valid_bt_mac(&d.address))
            .map(|d| BluetoothDevice {
                address: d.address.clone(),
                name: d.name.clone(),
                connected: d.connected,
                connecting: false,
            })
            .collect();
        out.sort_by(|a, b| a.address.cmp(&b.address));
        out
    }

    pub(super) fn drain_events(&mut self) -> Vec<BluezDbusEvent> {
        self.pending_events.drain(..).collect()
    }
}

pub(crate) struct BluezDbusClient {
    pub(super) transport: UnixDbusTransport,
    next_serial: u32,
    unique_name: String,
    rx_buf: Vec<u8>,
    pub(super) deferred: VecDeque<DbusMessage>,
    pub(super) state: BluezState,
}

impl BluezDbusClient {
    pub(crate) fn connect_system_bus() -> Result<Self, DbusError> {
        Self::from_transport(UnixDbusTransport::connect_system_bus()?, unsafe {
            libc::geteuid()
        })
    }

    pub(super) fn from_transport(
        mut transport: UnixDbusTransport,
        uid: u32,
    ) -> Result<Self, DbusError> {
        sasl_auth_external(&mut transport, uid)?;
        let mut client = Self {
            transport,
            next_serial: 1,
            unique_name: String::new(),
            rx_buf: Vec::with_capacity(4096),
            deferred: VecDeque::new(),
            state: BluezState::new(),
        };
        let hello = client.call_sync(DBUS_SERVICE, DBUS_PATH, DBUS_SERVICE, "Hello", vec![])?;
        client.unique_name = hello
            .first()
            .and_then(DbusValue::as_str)
            .unwrap_or_default()
            .into();
        // Omit `sender='org.bluez'` on BlueZ signals (matching `cprxd` and filtering strictly on
        // `/org/bluez` object paths + `org.bluez.{Adapter1,Device1}` interfaces in `handle_signal`)
        // so early-boot subscription before `bluetoothd` starts and restarts stay 100% resilient.
        for rule in [
            "type='signal',interface='org.freedesktop.DBus.ObjectManager',member='InterfacesAdded'",
            "type='signal',interface='org.freedesktop.DBus.ObjectManager',member='InterfacesRemoved'",
            "type='signal',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0='org.bluez.Device1'",
            "type='signal',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0='org.bluez.Adapter1'",
            "type='signal',sender='org.freedesktop.DBus',member='NameOwnerChanged',arg0='org.bluez'",
        ] {
            client.call_sync(
                DBUS_SERVICE,
                DBUS_PATH,
                DBUS_SERVICE,
                "AddMatch",
                vec![DbusValue::String(rule.into())],
            )?;
        }
        Ok(client)
    }

    pub(crate) fn unique_name(&self) -> &str {
        &self.unique_name
    }

    pub(crate) fn adapter(&self) -> Option<&BluezAdapterInfo> {
        self.state.adapter.as_ref()
    }

    pub(crate) fn device_name_for_path(&self, path: &str) -> Option<&str> {
        self.state.devices.get(path).map(|d| d.name.as_str())
    }

    pub(crate) fn is_device_connected(&self, mac: &str) -> bool {
        self.state
            .devices
            .values()
            .find(|d| d.address.eq_ignore_ascii_case(mac))
            .is_some_and(|d| d.connected)
    }

    pub(crate) fn is_device_paired_or_bonded(&self, path: &str) -> bool {
        self.state
            .devices
            .get(path)
            .is_some_and(BluezDeviceInfo::is_paired_or_bonded)
    }

    pub(crate) fn paired_devices(&self) -> Vec<BluetoothDevice> {
        self.state.paired_devices()
    }

    pub(crate) fn connect_device(&mut self, mac: &str) -> Result<u32, DbusError> {
        if !is_valid_bt_mac(mac) {
            return Err(DbusError::InvalidArg(format!("invalid MAC: {mac}")));
        }
        if self.is_device_connected(mac) {
            self.state
                .pending_events
                .push_back(BluezDbusEvent::DeviceConnectedChanged {
                    address: mac.to_ascii_uppercase(),
                    connected: true,
                });
            return Ok(0);
        }
        let p = self.resolve_device_path(mac)?;
        let serial = self.send_call(BLUEZ_SERVICE, &p, BLUEZ_IFACE_DEVICE, "Connect", vec![])?;
        self.state
            .pending_connects
            .insert(serial, mac.to_ascii_uppercase());
        Ok(serial)
    }

    pub(crate) fn disconnect_device(&mut self, mac: &str) -> Result<(), DbusError> {
        let p = self.resolve_device_path(mac)?;
        if let Err(e) = self.call_sync(BLUEZ_SERVICE, &p, BLUEZ_IFACE_DEVICE, "Disconnect", vec![])
        {
            if !e.is_remote(&[
                "org.bluez.Error.NotConnected",
                "org.freedesktop.DBus.Error.UnknownObject",
            ]) {
                return Err(e);
            }
        }
        Ok(())
    }

    pub(crate) fn set_device_trusted(&mut self, mac: &str, trusted: bool) -> Result<(), DbusError> {
        let p = self.resolve_device_path(mac)?;
        self.set_property(&p, BLUEZ_IFACE_DEVICE, "Trusted", DbusValue::Bool(trusted))?;
        if let Some(d) = self.state.devices.get_mut(&p) {
            d.trusted = trusted;
        }
        Ok(())
    }

    fn remove_device_path(&mut self, adapter_path: &str, dev_path: &str) -> Result<(), DbusError> {
        if let Err(e) = self.call_sync(
            BLUEZ_SERVICE,
            dev_path,
            BLUEZ_IFACE_DEVICE,
            "Disconnect",
            vec![],
        ) {
            if e.is_transport_fatal() {
                return Err(e);
            }
        }
        if let Err(e) = self.set_property(
            dev_path,
            BLUEZ_IFACE_DEVICE,
            "Trusted",
            DbusValue::Bool(false),
        ) {
            if e.is_transport_fatal() {
                return Err(e);
            }
        }
        if let Err(e) = self.call_sync(
            BLUEZ_SERVICE,
            adapter_path,
            BLUEZ_IFACE_ADAPTER,
            "RemoveDevice",
            vec![DbusValue::ObjectPath(dev_path.into())],
        ) {
            if !e.is_remote(&[
                "org.bluez.Error.DoesNotExist",
                "org.freedesktop.DBus.Error.UnknownObject",
            ]) {
                return Err(e);
            }
        }
        self.state.devices.remove(dev_path);
        Ok(())
    }

    pub(crate) fn forget_device(&mut self, mac: &str) -> Result<(), DbusError> {
        let adapter_path = self.state.adapter_path_or_err()?;
        let dev_path = self.resolve_device_path(mac)?;
        self.remove_device_path(&adapter_path, &dev_path)?;
        self.state.emit_snapshot_diffs();
        Ok(())
    }

    pub(crate) fn remove_all_devices(&mut self) -> Result<usize, DbusError> {
        let adapter_path = self.state.adapter_path_or_err()?;
        if let Err(e) = self.refresh_managed_objects() {
            if e.is_transport_fatal() {
                return Err(e);
            }
            eprintln!("mzdd: bluez remove_all refresh warn: {e}");
        }
        let paths: Vec<String> = self.state.devices.keys().cloned().collect();
        let mut removed = 0usize;
        let mut first_err: Option<DbusError> = None;
        for p in &paths {
            match self.remove_device_path(&adapter_path, p) {
                Ok(()) => removed += 1,
                Err(e) if e.is_transport_fatal() => {
                    self.state.emit_snapshot_diffs();
                    return Err(e);
                }
                Err(e) => {
                    eprintln!("mzdd: bluez remove_device({p}) failed: {e}");
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        self.state.emit_snapshot_diffs();
        match first_err {
            Some(e) => Err(e),
            None => Ok(removed),
        }
    }

    fn resolve_device_path(&self, mac: &str) -> Result<String, DbusError> {
        if !is_valid_bt_mac(mac) {
            return Err(DbusError::InvalidArg(format!("invalid MAC: {mac}")));
        }
        if let Some(d) = self
            .state
            .devices
            .values()
            .find(|d| d.address.eq_ignore_ascii_case(mac))
        {
            return Ok(d.path.clone());
        }
        let adapter_path = self.state.adapter_path_or_err()?;
        device_object_path(&adapter_path, mac).ok_or_else(|| DbusError::InvalidArg(mac.into()))
    }

    pub(super) fn send_property_set_async(
        &mut self,
        path: &str,
        iface: &str,
        prop: &str,
        value: DbusValue,
    ) -> Result<u32, DbusError> {
        self.send_call(
            BLUEZ_SERVICE,
            path,
            DBUS_IFACE_PROPS,
            "Set",
            vec![
                DbusValue::String(iface.into()),
                DbusValue::String(prop.into()),
                DbusValue::Variant(Box::new(value)),
            ],
        )
    }

    pub(super) fn set_property(
        &mut self,
        path: &str,
        iface: &str,
        prop: &str,
        value: DbusValue,
    ) -> Result<(), DbusError> {
        self.call_sync(
            BLUEZ_SERVICE,
            path,
            DBUS_IFACE_PROPS,
            "Set",
            vec![
                DbusValue::String(iface.into()),
                DbusValue::String(prop.into()),
                DbusValue::Variant(Box::new(value)),
            ],
        )?;
        Ok(())
    }

    pub(super) fn alloc_serial(&mut self) -> u32 {
        let s = self.next_serial;
        self.next_serial = self.next_serial.wrapping_add(1).max(1);
        s
    }

    fn send_call(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        body: Vec<DbusValue>,
    ) -> Result<u32, DbusError> {
        let serial = self.alloc_serial();
        let bytes = encode_message(&DbusMessage::call(serial, dest, path, iface, member, body))?;
        self.transport.write_all_bytes(&bytes)?;
        Ok(serial)
    }

    pub(super) fn call_sync(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        body: Vec<DbusValue>,
    ) -> Result<Vec<DbusValue>, DbusError> {
        let serial = self.send_call(dest, path, iface, member, body)?;
        let deadline = Instant::now() + SYNC_CALL_TIMEOUT;
        loop {
            if let Some(msg) = self.pop_buffered()? {
                if msg.reply_serial == Some(serial)
                    && (msg.msg_type == MSG_METHOD_RETURN || msg.msg_type == MSG_ERROR)
                {
                    return match msg.msg_type {
                        MSG_METHOD_RETURN => Ok(msg.body),
                        _ => Err(DbusError::Remote {
                            name: msg
                                .error_name
                                .unwrap_or_else(|| "org.freedesktop.DBus.Error.Failed".into()),
                            message: msg
                                .body
                                .first()
                                .and_then(DbusValue::as_str)
                                .unwrap_or_default()
                                .into(),
                        }),
                    };
                }
                if msg.msg_type == MSG_METHOD_CALL {
                    self.handle_incoming(msg)?;
                } else {
                    self.deferred.push_back(msg);
                }
                continue;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(DbusError::Timeout);
            }
            let mut tmp = [0u8; 4096];
            match self.transport.read_blocking_timeout(&mut tmp, rem) {
                Ok(0) => return Err(DbusError::Disconnected),
                Ok(n) => self.rx_buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::TimedOut => return Err(DbusError::Timeout),
                Err(e) => return Err(DbusError::Io(e.to_string())),
            }
        }
    }

    pub(super) fn drain_socket_nonblocking(&mut self) -> Result<(), DbusError> {
        let mut tmp = [0u8; 4096];
        for _ in 0..16 {
            match self.transport.read_nonblocking(&mut tmp) {
                Ok(0) => return Err(DbusError::Disconnected),
                Ok(n) => self.rx_buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(DbusError::Io(e.to_string())),
            }
        }
        while let Some(msg) = self.pop_buffered()? {
            self.deferred.push_back(msg);
        }
        Ok(())
    }

    fn pop_buffered(&mut self) -> Result<Option<DbusMessage>, DbusError> {
        let Some(total) = peek_message_len(&self.rx_buf)? else {
            return Ok(None);
        };
        let frame: Vec<u8> = self.rx_buf.drain(..total).collect();
        Ok(Some(decode_message(&frame)?))
    }
}
