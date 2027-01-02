// SPDX-License-Identifier: GPL-3.0-or-later
//! Direct pure-Rust BlueZ 5 D-Bus 1.0 client & headless `NoInputNoOutput` Agent1.
//!
//! Zero external crates (pure `std` + `libc`), zero `bluetoothctl` PTY scraping, and zero new
//! `DT_NEEDED` shared libraries in ARMv7 `mzdd`. Speaks binary D-Bus 1.0 directly over
//! `/run/dbus/system_bus_socket` / `/var/run/dbus/system_bus_socket`:
//! - `org.freedesktop.DBus.ObjectManager.GetManagedObjects` (adapter & device enumeration)
//! - `org.bluez.Adapter1` (`Powered`, `Alias`, `Discoverable`, `Pairable`, `PairableTimeout`,
//!   `DiscoverableTimeout`, `RemoveDevice`)
//! - `org.bluez.Device1` (`Connect`, `Disconnect`, `Trusted`, `Paired`, `Bonded`, `Connected`,
//!   `Address`, `Name`)
//! - `org.bluez.AgentManager1` + `org.bluez.Agent1` (`NoInputNoOutput` headless auto-accept for
//!   1-tap Wireless CarPlay & iAP2 `AuthorizeService`, plus non-blocking single-in-flight
//!   `Adapter1` mode transitions and bounded retries spanning past the 5.12 s BR/EDR page timeout).

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

mod bootstrap;
mod client;
mod mode;
mod pairing;
mod signals;
#[cfg(test)]
pub(crate) mod tests;
mod transport;
mod wire;

#[cfg(target_os = "linux")]
pub(crate) use client::BluezDbusClient;
#[cfg(any(target_os = "linux", test))]
pub(crate) use client::BluezDbusEvent;
#[cfg(test)]
pub(crate) use wire::{decode_message, encode_message, DbusMessage, DbusValue};

use std::time::Duration;

pub(crate) const DBUS_SYSTEM_SOCKET_PATHS: &[&str] = &[
    "/run/dbus/system_bus_socket",
    "/var/run/dbus/system_bus_socket",
];
pub(crate) const BLUEZ_SERVICE: &str = "org.bluez";
pub(crate) const BLUEZ_AGENT_PATH: &str = "/org/mzd/bt_agent";
pub(crate) const BLUEZ_AGENT_CAPABILITY: &str = "NoInputNoOutput";
pub(crate) const DISCOVERABLE_RETRY_BACKOFF_MS: u64 = 400;
pub(crate) const DISCOVERABLE_MAX_RETRIES: u8 = 18;
pub(crate) const ADAPTER_MODE_CALL_TIMEOUT_MS: u64 = 7_000;
const DISCOVERABLE_RETRY_WINDOW_MS: u64 = 6_800;
const DISABLE_MAX_RETRIES: u8 = 12;
const DISABLE_RETRY_WINDOW_MS: u64 = 5_500;
const DISCOVERABLE_STALE_SIGNAL_GRACE: Duration = Duration::from_millis(1_500);
const BOOTSTRAP_BUSY_MAX_ATTEMPTS: u8 = 4;
#[cfg(not(test))]
const BOOTSTRAP_BUSY_BACKOFF_MS: u64 = 100;
#[cfg(test)]
const BOOTSTRAP_BUSY_BACKOFF_MS: u64 = 1;

const DBUS_SERVICE: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const DBUS_IFACE_PROPS: &str = "org.freedesktop.DBus.Properties";
const DBUS_IFACE_OBJMGR: &str = "org.freedesktop.DBus.ObjectManager";
const DBUS_IFACE_PEER: &str = "org.freedesktop.DBus.Peer";
const BLUEZ_IFACE_ADAPTER: &str = "org.bluez.Adapter1";
const BLUEZ_IFACE_DEVICE: &str = "org.bluez.Device1";
const BLUEZ_IFACE_AGENT_MGR: &str = "org.bluez.AgentManager1";
const BLUEZ_IFACE_AGENT: &str = "org.bluez.Agent1";

const MSG_METHOD_CALL: u8 = 1;
const MSG_METHOD_RETURN: u8 = 2;
const MSG_ERROR: u8 = 3;
const MSG_SIGNAL: u8 = 4;
const FLAG_NO_REPLY_EXPECTED: u8 = 1;
const HDR_PATH: u8 = 1;
const HDR_INTERFACE: u8 = 2;
const HDR_MEMBER: u8 = 3;
const HDR_ERROR_NAME: u8 = 4;
const HDR_REPLY_SERIAL: u8 = 5;
const HDR_DESTINATION: u8 = 6;
const HDR_SENDER: u8 = 7;
const HDR_SIGNATURE: u8 = 8;

/// Strict `XX:XX:XX:XX:XX:XX` ASCII hex Bluetooth MAC validator.
pub(crate) fn is_valid_bt_mac(mac: &str) -> bool {
    let b = mac.as_bytes();
    if b.len() != 17 {
        return false;
    }
    for (idx, &ch) in b.iter().enumerate() {
        if idx % 3 == 2 {
            if ch != b':' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// Strict BlueZ device object path builder (`<adapter_path>/dev_XX_XX_XX_XX_XX_XX`).
pub(crate) fn device_object_path(adapter_path: &str, mac: &str) -> Option<String> {
    if !is_valid_bt_mac(mac) || !adapter_path.starts_with('/') {
        return None;
    }
    Some(format!(
        "{}/dev_{}",
        adapter_path.trim_end_matches('/'),
        mac.to_ascii_uppercase().replace(':', "_")
    ))
}

/// Extract a normalized `XX:XX:XX:XX:XX:XX` MAC from a BlueZ device object path.
pub(crate) fn mac_from_device_path(path: &str) -> Option<String> {
    let mac = path
        .rsplit('/')
        .next()?
        .strip_prefix("dev_")?
        .replace('_', ":")
        .to_ascii_uppercase();
    is_valid_bt_mac(&mac).then_some(mac)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DbusError {
    Io(String),
    Disconnected,
    Auth(String),
    Protocol(String),
    Timeout,
    Remote { name: String, message: String },
    NoAdapter,
    InvalidArg(String),
}

impl std::fmt::Display for DbusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "dbus io: {e}"),
            Self::Disconnected => write!(f, "dbus disconnected"),
            Self::Auth(e) => write!(f, "dbus auth: {e}"),
            Self::Protocol(e) => write!(f, "dbus protocol: {e}"),
            Self::Timeout => write!(f, "dbus timeout"),
            Self::Remote { name, message } => write!(f, "dbus error {name}: {message}"),
            Self::NoAdapter => write!(f, "no bluez adapter"),
            Self::InvalidArg(e) => write!(f, "invalid arg: {e}"),
        }
    }
}

impl DbusError {
    pub(crate) fn is_transport_fatal(&self) -> bool {
        matches!(self, Self::Disconnected | Self::Io(_) | Self::Protocol(_))
    }

    fn is_remote(&self, names: &[&str]) -> bool {
        matches!(self, Self::Remote { name, .. } if names.contains(&name.as_str()))
    }

    pub(super) fn is_transient_busy(&self) -> bool {
        match self {
            Self::Remote { name, message } => {
                name == "org.bluez.Error.Busy"
                    || name == "org.bluez.Error.InProgress"
                    || name == "org.bluez.Error.NotReady"
                    || (name == "org.bluez.Error.Failed"
                        && message.to_ascii_lowercase().contains("busy"))
            }
            _ => false,
        }
    }
}
