// SPDX-License-Identifier: GPL-3.0-or-later
//! Adapter pairing, discoverable/pairable retry state machine, discovery, and event polling for
//! [`BluezDbusClient`].

use super::client::{BluezDbusClient, BluezDbusEvent};
use super::transport::DbusTransport;
use super::wire::DbusValue;
use super::{
    DbusError, BLUEZ_IFACE_ADAPTER, BLUEZ_IFACE_DEVICE, DISCOVERABLE_MAX_RETRIES,
    DISCOVERABLE_RETRY_BACKOFF_MS, DISCOVERABLE_STALE_SIGNAL_GRACE,
};
use std::time::{Duration, Instant};

impl<T: DbusTransport> BluezDbusClient<T> {
    /// Record a pairing window requested before `bootstrap_bluez()` completes so bootstrap does
    /// not emit a transient `(false, false)` adapter state flicker right before enabling pairing,
    /// and pre-bootstrap stale `Adapter1` `PropertiesChanged(Discoverable=false)` signals cannot
    /// clear `desired_discoverable` or trip `pending_clear_pairable`.
    pub fn set_initial_pairing_intent(&mut self, discoverable: bool, timeout_s: u16) {
        self.desired_discoverable = discoverable;
        if discoverable {
            self.desired_discoverable_timeout_s = timeout_s;
            self.discoverable_grace_until = Some(Instant::now() + DISCOVERABLE_STALE_SIGNAL_GRACE);
            self.pending_clear_pairable = false;
        } else {
            self.discoverable_grace_until = None;
        }
    }

    fn set_pairable_internal(
        &mut self,
        enabled: bool,
        timeout_s: u16,
        emit_state: bool,
    ) -> Result<(), DbusError> {
        let p = self.adapter_path_or_err()?;
        if enabled {
            Self::warn_or_fatal(
                "PairableTimeout",
                self.set_property(
                    &p,
                    BLUEZ_IFACE_ADAPTER,
                    "PairableTimeout",
                    DbusValue::Uint32(u32::from(timeout_s)),
                ),
            )?;
        } else {
            self.pending_clear_pairable = false;
        }
        self.set_property(
            &p,
            BLUEZ_IFACE_ADAPTER,
            "Pairable",
            DbusValue::Bool(enabled),
        )?;
        if let Some(ref mut a) = self.adapter {
            a.pairable = enabled;
        }
        if emit_state {
            self.emit_adapter_state_if_changed();
        }
        Ok(())
    }

    pub fn set_pairable(&mut self, enabled: bool) -> Result<(), DbusError> {
        let timeout_s = if enabled {
            self.desired_discoverable_timeout_s
        } else {
            0
        };
        self.set_pairable_internal(enabled, timeout_s, true)
    }

    pub fn set_discoverable(&mut self, enabled: bool, timeout_s: u16) -> Result<(), DbusError> {
        #[cfg(test)]
        {
            self.pairing_cmd_gen = self.pairing_cmd_gen.wrapping_add(1);
        }
        self.desired_discoverable = enabled;
        if enabled {
            self.desired_discoverable_timeout_s = timeout_s;
            self.discoverable_grace_until = Some(Instant::now() + DISCOVERABLE_STALE_SIGNAL_GRACE);
        } else {
            self.discoverable_grace_until = None;
        }
        self.discoverable_retry_at = None;
        self.discoverable_retries_used = 0;
        self.pending_clear_pairable = false;
        if enabled {
            self.apply_discoverable_on(timeout_s)
        } else {
            let p = self.adapter_path_or_err()?;
            // Clear Pairable BEFORE Discoverable so we never emit a transient
            // `{ discoverable: false, pairable: true }` blip that would keep BT_PAIRING_ACTIVE set.
            Self::warn_or_fatal(
                "disable Pairable",
                self.set_property(&p, BLUEZ_IFACE_ADAPTER, "Pairable", DbusValue::Bool(false)),
            )?;
            self.set_property(
                &p,
                BLUEZ_IFACE_ADAPTER,
                "Discoverable",
                DbusValue::Bool(false),
            )?;
            if let Some(ref mut a) = self.adapter {
                a.pairable = false;
                a.discoverable = false;
            }
            self.emit_adapter_state_if_changed();
            Ok(())
        }
    }

    fn handle_discoverable_step_err(
        &mut self,
        step: &str,
        err: DbusError,
    ) -> Result<(), DbusError> {
        if err.is_transport_fatal() {
            return Err(err);
        }
        eprintln!("mzdd: bluez {step} failed: {err}");
        if self.discoverable_retries_used < DISCOVERABLE_MAX_RETRIES {
            self.discoverable_retry_at =
                Some(Instant::now() + Duration::from_millis(DISCOVERABLE_RETRY_BACKOFF_MS));
            Ok(())
        } else {
            self.desired_discoverable = false;
            self.discoverable_retry_at = None;
            self.discoverable_grace_until = None;
            self.pending_clear_pairable = false;
            let _ = self.set_pairable_internal(false, 0, false);
            if let Some(ref mut a) = self.adapter {
                a.discoverable = false;
                a.pairable = false;
            }
            self.last_emitted_adapter_state = Some((false, false));
            self.pending_events
                .push_back(BluezDbusEvent::DiscoverableFailed(err.to_string()));
            Ok(())
        }
    }

    fn apply_discoverable_on(&mut self, timeout_s: u16) -> Result<(), DbusError> {
        let adapter_path = match self.adapter_path_or_err() {
            Ok(p) => p,
            Err(DbusError::NoAdapter) => {
                if let Err(e) = self.refresh_managed_objects_internal(false) {
                    if e.is_transport_fatal() {
                        return Err(e);
                    }
                }
                match self.adapter_path_or_err() {
                    Ok(p) => p,
                    Err(e) => return self.handle_discoverable_step_err("adapter_lookup", e),
                }
            }
            Err(e) => return Err(e),
        };
        // Always assert Powered=true FIRST before enabling Pairable / Discoverable.
        if let Err(e) = self.set_property(
            &adapter_path,
            BLUEZ_IFACE_ADAPTER,
            "Powered",
            DbusValue::Bool(true),
        ) {
            return self.handle_discoverable_step_err("Powered=true", e);
        }
        if let Some(ref mut a) = self.adapter {
            a.powered = true;
        }
        Self::warn_or_fatal(
            "PairableTimeout",
            self.set_property(
                &adapter_path,
                BLUEZ_IFACE_ADAPTER,
                "PairableTimeout",
                DbusValue::Uint32(u32::from(timeout_s)),
            ),
        )?;
        if let Err(e) = self.set_property(
            &adapter_path,
            BLUEZ_IFACE_ADAPTER,
            "Pairable",
            DbusValue::Bool(true),
        ) {
            return self.handle_discoverable_step_err("Pairable=true", e);
        }
        if let Some(ref mut a) = self.adapter {
            a.pairable = true;
        }
        Self::warn_or_fatal(
            "DiscoverableTimeout",
            self.set_property(
                &adapter_path,
                BLUEZ_IFACE_ADAPTER,
                "DiscoverableTimeout",
                DbusValue::Uint32(u32::from(timeout_s)),
            ),
        )?;
        if let Err(e) = self.set_property(
            &adapter_path,
            BLUEZ_IFACE_ADAPTER,
            "Discoverable",
            DbusValue::Bool(true),
        ) {
            return self.handle_discoverable_step_err("Discoverable=true", e);
        }
        if let Some(ref mut a) = self.adapter {
            a.powered = true;
            a.pairable = true;
            a.discoverable = true;
        }
        self.discoverable_retries_used = 0;
        self.discoverable_retry_at = None;
        self.discoverable_grace_until = Some(Instant::now() + DISCOVERABLE_STALE_SIGNAL_GRACE);
        self.pending_clear_pairable = false;
        // Always emit confirmed `(true, true)` after all three properties succeed so `mzdd-core`
        // starts (or refreshes) the 120 s countdown strictly upon BlueZ confirmation.
        self.last_emitted_adapter_state = Some((true, true));
        self.pending_events
            .push_back(BluezDbusEvent::AdapterStateChanged {
                discoverable: true,
                pairable: true,
            });
        Ok(())
    }

    #[cfg(test)]
    fn adapter_call(&mut self, member: &str) -> Result<(), DbusError> {
        let p = self.adapter_path_or_err()?;
        self.call_sync(
            super::BLUEZ_SERVICE,
            &p,
            BLUEZ_IFACE_ADAPTER,
            member,
            vec![],
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub fn start_discovery(&mut self) -> Result<(), DbusError> {
        self.adapter_call("StartDiscovery")
    }

    #[cfg(test)]
    pub fn stop_discovery(&mut self) -> Result<(), DbusError> {
        self.adapter_call("StopDiscovery")
    }

    pub fn poll(&mut self) -> Result<Vec<BluezDbusEvent>, DbusError> {
        self.drain_socket_nonblocking()?;
        while let Some(msg) = self.deferred.pop_front() {
            self.handle_incoming(msg)?;
        }
        while let Some(path) = self.pending_trust_paths.pop_front() {
            if let Err(e) =
                self.set_property(&path, BLUEZ_IFACE_DEVICE, "Trusted", DbusValue::Bool(true))
            {
                if e.is_transport_fatal() {
                    return Err(e);
                }
                eprintln!("mzdd: bluez trust warn {path}: {e}");
            } else {
                if let Some(d) = self.devices.get_mut(&path) {
                    d.trusted = true;
                }
                eprintln!("mzdd: bluez device trusted path={path}");
            }
        }
        if self.pending_clear_pairable {
            self.pending_clear_pairable = false;
            self.desired_discoverable = false;
            self.discoverable_grace_until = None;
            if let Err(e) = self.set_pairable_internal(false, 0, true) {
                if e.is_transport_fatal() {
                    return Err(e);
                }
                eprintln!("mzdd: bluez clear pairable warn: {e}");
                if let Some(ref mut a) = self.adapter {
                    a.pairable = false;
                }
                self.emit_adapter_state_if_changed();
            }
        }
        if !self.desired_discoverable {
            self.discoverable_retry_at = None;
            self.discoverable_retries_used = 0;
        } else if let Some(due) = self.discoverable_retry_at {
            if Instant::now() >= due {
                self.discoverable_retry_at = None;
                if self.discoverable_retries_used < DISCOVERABLE_MAX_RETRIES {
                    self.discoverable_retries_used += 1;
                    eprintln!(
                        "mzdd: bluez retrying Discoverable=true ({}/{DISCOVERABLE_MAX_RETRIES})",
                        self.discoverable_retries_used
                    );
                    self.apply_discoverable_on(self.desired_discoverable_timeout_s)?;
                }
            }
        }
        Ok(self.pending_events.drain(..).collect())
    }
}
