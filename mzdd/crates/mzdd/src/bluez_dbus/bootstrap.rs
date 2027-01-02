// SPDX-License-Identifier: GPL-3.0-or-later
//! BlueZ 5 adapter/device bootstrap, agent registration, and managed-object enumeration.

use super::client::BluezDbusClient;
use super::wire::DbusValue;
use super::{
    DbusError, BLUEZ_AGENT_CAPABILITY, BLUEZ_AGENT_PATH, BLUEZ_IFACE_ADAPTER,
    BLUEZ_IFACE_AGENT_MGR, BLUEZ_SERVICE, BOOTSTRAP_BUSY_BACKOFF_MS, BOOTSTRAP_BUSY_MAX_ATTEMPTS,
    DBUS_IFACE_OBJMGR, DBUS_PATH, DBUS_SERVICE,
};
use mzdd_core::engine::DEFAULT_BT_ADAPTER_NAME;
use std::time::Duration;

impl BluezDbusClient {
    fn set_property_retry_busy(
        &mut self,
        path: &str,
        iface: &str,
        prop: &str,
        value: DbusValue,
    ) -> Result<(), DbusError> {
        for attempt in 0..BOOTSTRAP_BUSY_MAX_ATTEMPTS {
            match self.set_property(path, iface, prop, value.clone()) {
                Ok(()) => return Ok(()),
                Err(e) if e.is_transient_busy() && attempt + 1 < BOOTSTRAP_BUSY_MAX_ATTEMPTS => {
                    std::thread::sleep(Duration::from_millis(BOOTSTRAP_BUSY_BACKOFF_MS));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn bluez_name_has_owner(&mut self) -> Result<bool, DbusError> {
        let reply = self.call_sync(
            DBUS_SERVICE,
            DBUS_PATH,
            DBUS_SERVICE,
            "NameHasOwner",
            vec![DbusValue::String(BLUEZ_SERVICE.into())],
        )?;
        Ok(reply.first().and_then(DbusValue::as_bool).unwrap_or(false))
    }

    /// Bootstrap BlueZ `hci0`: verify `org.bluez` already has an owner on the system bus (so
    /// booting before `bluetoothd` starts never triggers spurious D-Bus service activation errors
    /// in `dbus.log`), enumerate managed objects (deferring snapshot emission until after
    /// `Alias` override to avoid a pre-override `"BlueZ 5.66"` flicker), register headless
    /// `NoInputNoOutput` Agent1, power adapter on (retrying transient `org.bluez.Error.Busy` while
    /// `bluetoothd` AutoEnable completes), set `Adapter1.Alias` to `adapter_alias`, and explicitly
    /// clear `Pairable = false` & `Discoverable = false` when idle so BlueZ's default
    /// `Pairable = true` never latches `BT_PAIRING_ACTIVE` or blocks CarPlay Wi-Fi radio coex.
    /// Note: on Linux 7.3.7 (`KERNEL_CONN_CONTROL`), BlueZ 5.66 intentionally clears global
    /// `MGMT_SETTING_CONNECTABLE` (`Connectable=no` in `MGMT_OP_READ_INFO`) when not discoverable
    /// while adding every paired BR/EDR device to the kernel accept list (`MGMT_OP_ADD_DEVICE`),
    /// so `hci_update_scan_sync()` keeps BR/EDR Page Scan enabled for inbound paired-phone
    /// reconnects without exposing the adapter to unpaired devices.
    pub(crate) fn bootstrap_bluez(&mut self, adapter_alias: &str) -> Result<bool, DbusError> {
        let alias = {
            let t = adapter_alias.trim();
            if t.is_empty() {
                DEFAULT_BT_ADAPTER_NAME
            } else {
                t
            }
        };
        if !self.bluez_name_has_owner()? {
            return Ok(false);
        }
        self.refresh_managed_objects_internal(false)?;
        let Some(p) = self.state.adapter.as_ref().map(|a| a.path.clone()) else {
            return Ok(false);
        };
        self.register_default_agent()?;
        self.set_property_retry_busy(&p, BLUEZ_IFACE_ADAPTER, "Powered", DbusValue::Bool(true))?;
        self.set_property_retry_busy(
            &p,
            BLUEZ_IFACE_ADAPTER,
            "Alias",
            DbusValue::String(alias.into()),
        )?;
        if let Some(ref mut a) = self.state.adapter {
            a.powered = true;
            a.alias = alias.into();
        }
        self.state.emit_snapshot_diffs();
        if !self.state.mode.pairing_active_intent {
            // Delegate idle Pairable=false / Discoverable=false to the single-owner async mode
            // reconciler so boot cleanup never blocks on 1.5 s sync timeouts or collides with a
            // concurrent EnablePairing request if cprxd is mid-5.12 s BR/EDR page in hci_sync.
            self.state.mode.request_disable_pairing(false);
            self.pump_mode_machine()?;
        }
        Ok(true)
    }

    pub(crate) fn register_default_agent(&mut self) -> Result<(), DbusError> {
        if let Err(e) = self.call_sync(
            BLUEZ_SERVICE,
            "/org/bluez",
            BLUEZ_IFACE_AGENT_MGR,
            "RegisterAgent",
            vec![
                DbusValue::ObjectPath(BLUEZ_AGENT_PATH.into()),
                DbusValue::String(BLUEZ_AGENT_CAPABILITY.into()),
            ],
        ) {
            if !e.is_remote(&["org.bluez.Error.AlreadyExists"]) {
                return Err(e);
            }
        }
        self.call_sync(
            BLUEZ_SERVICE,
            "/org/bluez",
            BLUEZ_IFACE_AGENT_MGR,
            "RequestDefaultAgent",
            vec![DbusValue::ObjectPath(BLUEZ_AGENT_PATH.into())],
        )?;
        Ok(())
    }

    pub(crate) fn refresh_managed_objects(&mut self) -> Result<(), DbusError> {
        self.refresh_managed_objects_internal(true)
    }

    pub(super) fn refresh_managed_objects_internal(
        &mut self,
        emit_diffs: bool,
    ) -> Result<(), DbusError> {
        let reply = self.call_sync(
            BLUEZ_SERVICE,
            "/",
            DBUS_IFACE_OBJMGR,
            "GetManagedObjects",
            vec![],
        )?;
        self.state.adapter = None;
        self.state.devices.clear();
        if let Some(objects) = reply.first().and_then(DbusValue::as_dict) {
            for (pv, iv) in objects {
                if let (Some(path), Some(ifaces)) = (pv.as_str(), iv.as_dict()) {
                    self.state.ingest_interfaces(path, ifaces, false);
                }
            }
        }
        if emit_diffs {
            self.state.emit_snapshot_diffs();
        }
        Ok(())
    }
}
