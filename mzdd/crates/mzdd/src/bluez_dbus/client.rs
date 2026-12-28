// SPDX-License-Identifier: GPL-3.0-or-later
//! High-level BlueZ 5 D-Bus client: RPC transport, message framing, and device commands.

use super::transport::{sasl_auth_external, DbusTransport, UnixDbusTransport};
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
pub struct BluezDeviceInfo {
    pub path: String,
    pub address: String,
    pub name: String,
    pub paired: bool,
    pub bonded: bool,
    pub trusted: bool,
    pub connected: bool,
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
    pub fn is_paired_or_bonded(&self) -> bool {
        self.paired || self.bonded
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BluezAdapterInfo {
    pub path: String,
    pub address: String,
    pub alias: String,
    pub powered: bool,
    pub discoverable: bool,
    pub pairable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BluezDbusEvent {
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
        reason: String,
    },
    DiscoverableFailed(String),
    AgentAuthorized {
        device_path: String,
        uuid: Option<String>,
    },
    AgentCancelled,
    BluezOwnerChanged {
        online: bool,
    },
    /// Active `org.bluez.Adapter1` disappeared (`InterfacesRemoved`) while `bluetoothd` stayed up.
    AdapterRemoved,
}

pub(super) struct PendingAsyncCall {
    pub(super) member: &'static str,
    pub(super) address: String,
}

pub struct BluezDbusClient<T: DbusTransport> {
    pub(super) transport: T,
    next_serial: u32,
    unique_name: String,
    rx_buf: Vec<u8>,
    pub(super) deferred: VecDeque<DbusMessage>,
    pub(super) adapter: Option<BluezAdapterInfo>,
    pub(super) devices: BTreeMap<String, BluezDeviceInfo>,
    #[cfg(test)]
    pub(super) agent_registered: bool,
    pub(super) last_emitted_paired: Option<Vec<BluetoothDevice>>,
    pub(super) last_emitted_alias: Option<String>,
    pub(super) last_emitted_adapter_state: Option<(bool, bool)>,
    pub(super) pending_events: VecDeque<BluezDbusEvent>,
    pub(super) pending_trust_paths: VecDeque<String>,
    pub(super) pending_async_calls: BTreeMap<u32, PendingAsyncCall>,
    pub(super) discoverable_retry_at: Option<Instant>,
    pub(super) discoverable_retries_used: u8,
    pub(super) desired_discoverable: bool,
    pub(super) desired_discoverable_timeout_s: u16,
    #[cfg(test)]
    pub(super) pairing_cmd_gen: u64,
    pub(super) discoverable_grace_until: Option<Instant>,
    pub(super) pending_clear_pairable: bool,
}

impl BluezDbusClient<UnixDbusTransport> {
    pub fn connect_system_bus() -> Result<Self, DbusError> {
        Self::from_transport(UnixDbusTransport::connect_system_bus()?, unsafe {
            libc::geteuid()
        })
    }
}

impl<T: DbusTransport> BluezDbusClient<T> {
    pub fn from_transport(mut transport: T, uid: u32) -> Result<Self, DbusError> {
        sasl_auth_external(&mut transport, uid)?;
        let mut client = Self {
            transport,
            next_serial: 1,
            unique_name: String::new(),
            rx_buf: Vec::with_capacity(4096),
            deferred: VecDeque::new(),
            adapter: None,
            devices: BTreeMap::new(),
            #[cfg(test)]
            agent_registered: false,
            last_emitted_paired: None,
            last_emitted_alias: None,
            last_emitted_adapter_state: None,
            pending_events: VecDeque::new(),
            pending_trust_paths: VecDeque::new(),
            pending_async_calls: BTreeMap::new(),
            discoverable_retry_at: None,
            discoverable_retries_used: 0,
            desired_discoverable: false,
            desired_discoverable_timeout_s: 120,
            #[cfg(test)]
            pairing_cmd_gen: 0,
            discoverable_grace_until: None,
            pending_clear_pairable: false,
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

    pub fn unique_name(&self) -> &str {
        &self.unique_name
    }

    pub fn adapter(&self) -> Option<&BluezAdapterInfo> {
        self.adapter.as_ref()
    }

    pub fn device_name_for_path(&self, path: &str) -> Option<&str> {
        self.devices.get(path).map(|d| d.name.as_str())
    }

    pub fn is_device_connected(&self, mac: &str) -> bool {
        self.devices
            .values()
            .find(|d| d.address.eq_ignore_ascii_case(mac))
            .is_some_and(|d| d.connected)
    }

    pub fn is_device_paired_or_bonded(&self, path: &str) -> bool {
        self.devices
            .get(path)
            .is_some_and(BluezDeviceInfo::is_paired_or_bonded)
    }

    #[cfg(test)]
    pub fn pairing_cmd_gen(&self) -> u64 {
        self.pairing_cmd_gen
    }

    #[cfg(test)]
    pub fn agent_registered(&self) -> bool {
        self.agent_registered
    }

    #[cfg(test)]
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    pub fn paired_devices(&self) -> Vec<BluetoothDevice> {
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

    pub(super) fn warn_or_fatal(ctx: &str, res: Result<(), DbusError>) -> Result<(), DbusError> {
        match res {
            Ok(()) => Ok(()),
            Err(e) if e.is_transport_fatal() => Err(e),
            Err(e) => {
                eprintln!("mzdd: bluez {ctx} warn: {e}");
                Ok(())
            }
        }
    }

    fn device_async_call(&mut self, mac: &str, member: &'static str) -> Result<u32, DbusError> {
        let p = self.resolve_device_path(mac)?;
        let serial = self.send_call(BLUEZ_SERVICE, &p, BLUEZ_IFACE_DEVICE, member, vec![])?;
        self.pending_async_calls.insert(
            serial,
            PendingAsyncCall {
                member,
                address: mac.to_ascii_uppercase(),
            },
        );
        Ok(serial)
    }

    pub fn connect_device(&mut self, mac: &str) -> Result<u32, DbusError> {
        if !is_valid_bt_mac(mac) {
            return Err(DbusError::InvalidArg(format!("invalid MAC: {mac}")));
        }
        if self.is_device_connected(mac) {
            self.pending_events
                .push_back(BluezDbusEvent::DeviceConnectedChanged {
                    address: mac.to_ascii_uppercase(),
                    connected: true,
                });
            return Ok(0);
        }
        self.device_async_call(mac, "Connect")
    }

    #[cfg(test)]
    pub fn pair_device(&mut self, mac: &str) -> Result<u32, DbusError> {
        self.device_async_call(mac, "Pair")
    }

    pub fn disconnect_device(&mut self, mac: &str) -> Result<(), DbusError> {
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

    pub fn set_device_trusted(&mut self, mac: &str, trusted: bool) -> Result<(), DbusError> {
        let p = self.resolve_device_path(mac)?;
        self.set_property(&p, BLUEZ_IFACE_DEVICE, "Trusted", DbusValue::Bool(trusted))?;
        if let Some(d) = self.devices.get_mut(&p) {
            d.trusted = trusted;
        }
        Ok(())
    }

    fn remove_device_path(&mut self, adapter_path: &str, dev_path: &str) -> Result<(), DbusError> {
        let _ = self.call_sync(
            BLUEZ_SERVICE,
            dev_path,
            BLUEZ_IFACE_DEVICE,
            "Disconnect",
            vec![],
        );
        let _ = self.set_property(
            dev_path,
            BLUEZ_IFACE_DEVICE,
            "Trusted",
            DbusValue::Bool(false),
        );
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
        self.devices.remove(dev_path);
        Ok(())
    }

    pub fn forget_device(&mut self, mac: &str) -> Result<(), DbusError> {
        let adapter_path = self.adapter_path_or_err()?;
        let dev_path = self.resolve_device_path(mac)?;
        self.remove_device_path(&adapter_path, &dev_path)?;
        self.emit_snapshot_diffs();
        Ok(())
    }

    pub fn remove_all_devices(&mut self) -> Result<usize, DbusError> {
        let adapter_path = self.adapter_path_or_err()?;
        let _ = self.refresh_managed_objects();
        let paths: Vec<String> = self.devices.keys().cloned().collect();
        let removed = paths
            .iter()
            .filter(|p| self.remove_device_path(&adapter_path, p).is_ok())
            .count();
        self.emit_snapshot_diffs();
        Ok(removed)
    }

    pub(super) fn adapter_path_or_err(&self) -> Result<String, DbusError> {
        self.adapter
            .as_ref()
            .map(|a| a.path.clone())
            .ok_or(DbusError::NoAdapter)
    }

    fn resolve_device_path(&self, mac: &str) -> Result<String, DbusError> {
        if !is_valid_bt_mac(mac) {
            return Err(DbusError::InvalidArg(format!("invalid MAC: {mac}")));
        }
        if let Some(d) = self
            .devices
            .values()
            .find(|d| d.address.eq_ignore_ascii_case(mac))
        {
            return Ok(d.path.clone());
        }
        let adapter_path = self.adapter_path_or_err()?;
        device_object_path(&adapter_path, mac).ok_or_else(|| DbusError::InvalidArg(mac.into()))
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
