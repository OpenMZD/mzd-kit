// SPDX-License-Identifier: GPL-3.0-or-later
//! Incoming BlueZ D-Bus signal ingestion, headless `Agent1` method handling, and event diffing.

use super::client::{
    BluezAdapterInfo, BluezDbusClient, BluezDbusEvent, BluezDeviceInfo, BluezState,
};
use super::mode::ModeGoal;
use super::wire::{encode_message, DbusMessage, DbusValue};
use super::{
    is_valid_bt_mac, mac_from_device_path, DbusError, BLUEZ_AGENT_PATH, BLUEZ_IFACE_ADAPTER,
    BLUEZ_IFACE_AGENT, BLUEZ_IFACE_DEVICE, BLUEZ_SERVICE, DBUS_IFACE_OBJMGR, DBUS_IFACE_PEER,
    DBUS_IFACE_PROPS, DBUS_SERVICE, FLAG_NO_REPLY_EXPECTED, MSG_ERROR, MSG_METHOD_CALL,
    MSG_METHOD_RETURN, MSG_SIGNAL,
};
use mzdd_core::engine::DEFAULT_BT_ADAPTER_NAME;
use std::time::Instant;

#[derive(Default)]
struct AdapterPropsDelta {
    disc_became_true: bool,
    disc_became_false: bool,
}

impl BluezState {
    fn authorize_agent_device(&mut self, dev: &str) {
        if !dev.is_empty() {
            self.pending_trust_paths.push_back(dev.into());
            self.pending_events
                .push_back(BluezDbusEvent::AgentAuthorized {
                    device_path: dev.into(),
                });
        }
    }

    pub(super) fn handle_agent_call_body(&mut self, msg: &DbusMessage) -> Option<Vec<DbusValue>> {
        let iface = msg.interface.as_deref().unwrap_or_default();
        let member = msg.member.as_deref().unwrap_or_default();
        let path = msg.path.as_deref().unwrap_or_default();
        if iface == DBUS_IFACE_PEER && member == "Ping" {
            return Some(vec![]);
        }
        if path != BLUEZ_AGENT_PATH || (!iface.is_empty() && iface != BLUEZ_IFACE_AGENT) {
            return None;
        }
        let dev = msg.body.first().and_then(DbusValue::as_str).unwrap_or("");
        match member {
            "AuthorizeService" | "RequestAuthorization" | "RequestConfirmation" => {
                let uuid = if member == "AuthorizeService" {
                    msg.body.get(1).and_then(DbusValue::as_str).unwrap_or("-")
                } else {
                    "-"
                };
                eprintln!("mzdd: bluez agent {member} dev={dev} uuid={uuid}");
                self.authorize_agent_device(dev);
                Some(vec![])
            }
            "RequestPinCode" => {
                eprintln!("mzdd: bluez agent RequestPinCode dev={dev}");
                self.authorize_agent_device(dev);
                Some(vec![DbusValue::String("0000".into())])
            }
            "RequestPasskey" => {
                eprintln!("mzdd: bluez agent RequestPasskey dev={dev}");
                self.authorize_agent_device(dev);
                Some(vec![DbusValue::Uint32(0)])
            }
            "DisplayPinCode" | "DisplayPasskey" => {
                eprintln!("mzdd: bluez agent {member} dev={dev}");
                Some(vec![])
            }
            "Cancel" => {
                eprintln!("mzdd: bluez agent Cancel");
                self.pending_events
                    .push_back(BluezDbusEvent::AgentCancelled);
                Some(vec![])
            }
            "Release" => {
                eprintln!("mzdd: bluez agent Release");
                Some(vec![])
            }
            _ => None,
        }
    }

    pub(super) fn handle_async_connect_reply(&mut self, msg: &DbusMessage) {
        let Some(rs) = msg.reply_serial else {
            return;
        };
        let Some(address) = self.pending_connects.remove(&rs) else {
            return;
        };
        if msg.msg_type != MSG_ERROR {
            return;
        }
        let err_name = msg.error_name.as_deref().unwrap_or("Error");
        let err_msg = msg
            .body
            .first()
            .and_then(DbusValue::as_str)
            .unwrap_or_default();
        eprintln!("mzdd: bluez async Connect({address}) failed: {err_name}: {err_msg}");
        if err_name == "org.bluez.Error.AlreadyConnected" {
            self.pending_events
                .push_back(BluezDbusEvent::DeviceConnectedChanged {
                    address,
                    connected: true,
                });
        } else {
            self.pending_events
                .push_back(BluezDbusEvent::DeviceConnectFailed { address });
        }
    }

    pub(super) fn handle_signal(&mut self, msg: DbusMessage, now: Instant) {
        let iface = msg.interface.as_deref().unwrap_or_default();
        let member = msg.member.as_deref().unwrap_or_default();
        match (iface, member) {
            (DBUS_IFACE_OBJMGR, "InterfacesAdded") => {
                if let (Some(p), Some(i)) = (
                    msg.body.first().and_then(DbusValue::as_str),
                    msg.body.get(1).and_then(DbusValue::as_dict),
                ) {
                    if p.starts_with("/org/bluez") {
                        self.ingest_interfaces(p, i, true);
                        self.emit_snapshot_diffs();
                    }
                }
            }
            (DBUS_IFACE_OBJMGR, "InterfacesRemoved") => {
                if let (Some(p), Some(rem)) = (
                    msg.body.first().and_then(DbusValue::as_str),
                    msg.body.get(1).and_then(DbusValue::as_array),
                ) {
                    if p.starts_with("/org/bluez") {
                        let mut adapter_removed = false;
                        for iv in rem {
                            if iv.as_str() == Some(BLUEZ_IFACE_DEVICE) {
                                self.devices.remove(p);
                            } else if iv.as_str() == Some(BLUEZ_IFACE_ADAPTER)
                                && self.adapter.as_ref().is_some_and(|a| a.path == p)
                            {
                                self.adapter = None;
                                self.devices.clear();
                                self.last_emitted_paired = None;
                                adapter_removed = true;
                            }
                        }
                        if adapter_removed {
                            self.mode.reset_transport_state();
                            self.pending_events
                                .push_back(BluezDbusEvent::AdapterRemoved);
                        } else {
                            self.emit_snapshot_diffs();
                        }
                    }
                }
            }
            (DBUS_IFACE_PROPS, "PropertiesChanged") => {
                let (Some(p), Some(ci), Some(props)) = (
                    msg.path.as_deref(),
                    msg.body.first().and_then(DbusValue::as_str),
                    msg.body.get(1).and_then(DbusValue::as_dict),
                ) else {
                    return;
                };
                if !p.starts_with("/org/bluez") {
                    return;
                }
                if ci == BLUEZ_IFACE_ADAPTER {
                    let protect_pairing = self.mode.protect_pairing(now);
                    let delta = self.apply_adapter_props(p, props, protect_pairing);
                    if let Some(ref a) = self.adapter {
                        if delta.disc_became_true
                            && self
                                .mode
                                .on_external_discoverable_on(a.powered && a.pairable, now)
                        {
                            self.last_emitted_adapter_state = None;
                        } else if !a.powered && self.mode.pairing_active_intent && !protect_pairing
                        {
                            self.mode.abort_pairing_state();
                            self.last_emitted_adapter_state = Some((false, false));
                            self.pending_events
                                .push_back(BluezDbusEvent::DiscoverableFailed(
                                    "Bluetooth adapter powered off".into(),
                                ));
                        } else if delta.disc_became_false && self.mode.goal == ModeGoal::Idle {
                            self.mode.on_external_discoverable_off(a.pairable);
                        }
                    }
                    self.emit_snapshot_diffs();
                    self.emit_adapter_state_if_changed(now);
                } else if ci == BLUEZ_IFACE_DEVICE {
                    self.apply_device_props(p, props, true);
                    self.emit_snapshot_diffs();
                }
            }
            (DBUS_SERVICE, "NameOwnerChanged")
                if msg.body.first().and_then(DbusValue::as_str) == Some(BLUEZ_SERVICE) =>
            {
                let online = !msg
                    .body
                    .get(2)
                    .and_then(DbusValue::as_str)
                    .unwrap_or("")
                    .is_empty();
                self.pending_connects.clear();
                self.mode.reset_transport_state();
                if !online {
                    self.adapter = None;
                    self.devices.clear();
                    self.last_emitted_paired = None;
                }
                self.pending_events
                    .push_back(BluezDbusEvent::BluezOwnerChanged { online });
            }
            _ => {}
        }
    }

    pub(super) fn ingest_interfaces(
        &mut self,
        path: &str,
        ifaces: &[(DbusValue, DbusValue)],
        live: bool,
    ) {
        for (iv, pv) in ifaces {
            if let (Some(iface), Some(props)) = (iv.as_str(), pv.as_dict()) {
                match iface {
                    BLUEZ_IFACE_ADAPTER
                        if self.adapter.is_none()
                            || self.adapter.as_ref().is_some_and(|a| a.path == path) =>
                    {
                        self.apply_adapter_props(path, props, false);
                    }
                    BLUEZ_IFACE_DEVICE => self.apply_device_props(path, props, live),
                    _ => {}
                }
            }
        }
    }

    fn apply_adapter_props(
        &mut self,
        path: &str,
        props: &[(DbusValue, DbusValue)],
        protect_pairing: bool,
    ) -> AdapterPropsDelta {
        let a = self.adapter.get_or_insert_with(|| BluezAdapterInfo {
            path: path.into(),
            alias: DEFAULT_BT_ADAPTER_NAME.into(),
            powered: false,
            discoverable: false,
            pairable: false,
        });
        if a.path != path {
            return AdapterPropsDelta::default();
        }
        let mut delta = AdapterPropsDelta::default();
        for (k, v) in props {
            match k.as_str() {
                Some("Alias") => {
                    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        a.alias = s.into();
                    }
                }
                Some("Powered") => {
                    if let Some(b) = v.as_bool() {
                        if b || !protect_pairing {
                            a.powered = b;
                        }
                    }
                }
                Some("Discoverable") => {
                    if let Some(b) = v.as_bool() {
                        if b {
                            a.discoverable = true;
                            delta.disc_became_true = true;
                        } else if !protect_pairing {
                            a.discoverable = false;
                            delta.disc_became_false = true;
                        }
                    }
                }
                Some("Pairable") => {
                    if let Some(b) = v.as_bool() {
                        if b || !protect_pairing {
                            a.pairable = b;
                        }
                    }
                }
                _ => {}
            }
        }
        delta
    }

    fn apply_device_props(&mut self, path: &str, props: &[(DbusValue, DbusValue)], live: bool) {
        let e = self
            .devices
            .entry(path.into())
            .or_insert_with(|| BluezDeviceInfo {
                path: path.into(),
                address: mac_from_device_path(path).unwrap_or_default(),
                name: "Bluetooth Device".into(),
                paired: false,
                bonded: false,
                trusted: false,
                connected: false,
            });
        let was_paired = e.is_paired_or_bonded();
        let was_conn = e.connected;
        let mut name_p = None;
        let mut alias_p = None;
        let mut paired_upd = None;
        let mut bonded_upd = None;
        for (k, v) in props {
            match k.as_str() {
                Some("Address") => {
                    if let Some(s) = v.as_str().filter(|s| is_valid_bt_mac(s)) {
                        e.address = s.to_ascii_uppercase();
                    }
                }
                Some("Name") => {
                    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        name_p = Some(s.to_string());
                    }
                }
                Some("Alias") => {
                    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        alias_p = Some(s.to_string());
                    }
                }
                Some("Paired") => {
                    if let Some(b) = v.as_bool() {
                        paired_upd = Some(b);
                    }
                }
                Some("Bonded") => {
                    if let Some(b) = v.as_bool() {
                        bonded_upd = Some(b);
                    }
                }
                Some("Trusted") => {
                    if let Some(b) = v.as_bool() {
                        e.trusted = b;
                    }
                }
                Some("Connected") => {
                    if let Some(b) = v.as_bool() {
                        e.connected = b;
                    }
                }
                _ => {}
            }
        }
        if let Some(b) = bonded_upd {
            e.bonded = b;
        }
        if let Some(p) = paired_upd {
            e.paired = p;
            if !p && bonded_upd != Some(true) {
                e.bonded = false;
            }
        }
        if let Some(n) = name_p {
            e.name = n;
        } else if let Some(a) = alias_p {
            if e.name == "Bluetooth Device" || !is_valid_bt_mac(&a.replace('-', ":")) {
                e.name = a;
            }
        }
        let is_paired = e.is_paired_or_bonded();
        let newly_paired = live && !was_paired && is_paired;
        let conn_changed = live && was_conn != e.connected;
        let addr = e.address.clone();
        let name = e.name.clone();
        let paired_now = e.paired;
        let bonded_now = e.bonded;
        let trusted_now = e.trusted;
        let conn = e.connected;
        if newly_paired {
            eprintln!(
                "mzdd: bluez device paired addr={addr} name=\"{name}\" paired={paired_now} bonded={bonded_now} trusted={trusted_now}"
            );
            if !trusted_now {
                self.pending_trust_paths.push_back(path.into());
            }
            // Do NOT prematurely slam Discoverable=false / Pairable=false on bare `Bonded=true`
            // before iAP2/CarPlay connects — the Guest closes the pairing window via
            // `CmdBtCancelPairing` once handoff completes (or the 120 s timer expires).
        }
        if conn_changed && is_valid_bt_mac(&addr) {
            self.pending_events
                .push_back(BluezDbusEvent::DeviceConnectedChanged {
                    address: addr,
                    connected: conn,
                });
        }
    }

    pub(super) fn emit_adapter_state_if_changed(&mut self, now: Instant) {
        if let Some(ref a) = self.adapter {
            // Suppress intermediate states while EnablePairing is still converging (the final
            // step emits the authoritative `(true, true)`), while start grace protects against
            // stale `Discoverable=false`, or while DisablePairing / Pairable cleanup is pending.
            if matches!(self.mode.goal, ModeGoal::EnablePairing { .. })
                || self.mode.is_disabling_or_clearing()
                || (self.mode.protect_pairing(now) && (!a.discoverable || !a.pairable))
            {
                return;
            }
            let state = if a.powered {
                (a.discoverable, a.pairable)
            } else {
                (false, false)
            };
            if self.last_emitted_adapter_state != Some(state) {
                self.last_emitted_adapter_state = Some(state);
                self.pending_events
                    .push_back(BluezDbusEvent::AdapterStateChanged {
                        discoverable: state.0,
                        pairable: state.1,
                    });
            }
        }
    }

    pub(super) fn emit_snapshot_diffs(&mut self) {
        if let Some(ref a) = self.adapter {
            if self.last_emitted_alias.as_deref() != Some(a.alias.as_str()) {
                self.last_emitted_alias = Some(a.alias.clone());
                self.pending_events
                    .push_back(BluezDbusEvent::AdapterAliasChanged(a.alias.clone()));
            }
        }
        let paired = self.paired_devices();
        if self.last_emitted_paired.as_ref() != Some(&paired) {
            self.last_emitted_paired = Some(paired.clone());
            self.pending_events
                .push_back(BluezDbusEvent::PairedDevicesChanged(paired));
        }
    }
}

impl BluezDbusClient {
    pub(super) fn handle_incoming(&mut self, msg: DbusMessage) -> Result<(), DbusError> {
        match msg.msg_type {
            MSG_METHOD_CALL => {
                let member = msg.member.as_deref().unwrap_or_default().to_owned();
                let reply_body = self.state.handle_agent_call_body(&msg);
                if (msg.flags & FLAG_NO_REPLY_EXPECTED) == 0 {
                    let serial = self.alloc_serial();
                    let reply = match reply_body {
                        Some(body) => {
                            DbusMessage::reply(serial, msg.serial, msg.sender, None, body)
                        }
                        None => DbusMessage::reply(
                            serial,
                            msg.serial,
                            msg.sender,
                            Some("org.freedesktop.DBus.Error.UnknownMethod".into()),
                            vec![DbusValue::String(member)],
                        ),
                    };
                    self.transport.write_all_bytes(&encode_message(&reply)?)?;
                }
            }
            MSG_SIGNAL => self.state.handle_signal(msg, Instant::now()),
            MSG_METHOD_RETURN | MSG_ERROR => {
                if let Some(rs) = msg.reply_serial {
                    if self.state.mode.matches_in_flight(rs) {
                        let res = match msg.msg_type {
                            MSG_METHOD_RETURN => Ok(()),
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
                        self.state.on_mode_call_reply(rs, res, Instant::now())?;
                    } else {
                        self.state.handle_async_connect_reply(&msg);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}
