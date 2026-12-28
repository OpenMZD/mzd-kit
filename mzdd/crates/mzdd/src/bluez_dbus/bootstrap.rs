// SPDX-License-Identifier: GPL-3.0-or-later
//! BlueZ 5 adapter/device bootstrap, agent registration, and managed-object enumeration.

use super::client::BluezDbusClient;
use super::transport::DbusTransport;
use super::wire::DbusValue;
use super::{
    DbusError, BLUEZ_AGENT_CAPABILITY, BLUEZ_AGENT_PATH, BLUEZ_IFACE_ADAPTER,
    BLUEZ_IFACE_AGENT_MGR, BLUEZ_SERVICE, BOOTSTRAP_BUSY_BACKOFF_MS, BOOTSTRAP_BUSY_MAX_ATTEMPTS,
    DBUS_IFACE_OBJMGR, DBUS_PATH, DBUS_SERVICE,
};
use mzdd_core::engine::DEFAULT_BT_ADAPTER_NAME;
use std::time::Duration;

impl<T: DbusTransport> BluezDbusClient<T> {
    fn is_busy_err(err: &DbusError) -> bool {
        err.is_remote(&[
            "org.bluez.Error.Busy",
            "org.bluez.Error.InProgress",
            "org.bluez.Error.NotReady",
        ])
    }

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
                Err(e) if Self::is_busy_err(&e) && attempt + 1 < BOOTSTRAP_BUSY_MAX_ATTEMPTS => {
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
    pub fn bootstrap_bluez(&mut self, adapter_alias: &str) -> Result<bool, DbusError> {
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
        let Some(p) = self.adapter.as_ref().map(|a| a.path.clone()) else {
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
        if !self.desired_discoverable {
            Self::warn_or_fatal(
                "bootstrap Pairable=false",
                self.set_property_retry_busy(
                    &p,
                    BLUEZ_IFACE_ADAPTER,
                    "Pairable",
                    DbusValue::Bool(false),
                ),
            )?;
            Self::warn_or_fatal(
                "bootstrap Discoverable=false",
                self.set_property_retry_busy(
                    &p,
                    BLUEZ_IFACE_ADAPTER,
                    "Discoverable",
                    DbusValue::Bool(false),
                ),
            )?;
            self.pending_clear_pairable = false;
        }
        if let Some(ref mut a) = self.adapter {
            a.powered = true;
            a.alias = alias.into();
            if !self.desired_discoverable {
                a.pairable = false;
                a.discoverable = false;
            }
        }
        self.emit_snapshot_diffs();
        if !self.desired_discoverable {
            self.emit_adapter_state_if_changed();
        }
        Ok(true)
    }

    pub fn register_default_agent(&mut self) -> Result<(), DbusError> {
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
        #[cfg(test)]
        {
            self.agent_registered = true;
        }
        Ok(())
    }

    pub fn refresh_managed_objects(&mut self) -> Result<(), DbusError> {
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
        self.adapter = None;
        self.devices.clear();
        if let Some(objects) = reply.first().and_then(DbusValue::as_dict) {
            for (pv, iv) in objects {
                if let (Some(path), Some(ifaces)) = (pv.as_str(), iv.as_dict()) {
                    self.ingest_interfaces(path, ifaces, false);
                }
            }
        }
        if emit_diffs {
            self.emit_snapshot_diffs();
        }
        Ok(())
    }
}
