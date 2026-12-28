// SPDX-License-Identifier: GPL-3.0-or-later
//! Background `"mzd-bt"` Linux thread driving BlueZ 5 directly over D-Bus 1.0.

#[cfg(test)]
#[path = "linux_tests.rs"]
mod tests;

use crate::bluez_dbus::{
    is_valid_bt_mac, mac_from_device_path, BluezDbusClient, BluezDbusEvent, DbusError,
    DbusTransport, UnixDbusTransport, DBUS_SYSTEM_SOCKET_PATHS,
};
use mzdd_core::engine::{BtBackendUpdate, BtHwCommand};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const BT_UNAVAILABLE_FAULT: &str = "Bluetooth D-Bus service unavailable";
const BT_ADAPTER_UNAVAILABLE_FAULT: &str = "Bluetooth adapter (hci0) unavailable";
const BT_ADAPTER_NOT_READY_FAULT: &str = "Bluetooth adapter not ready";
const PAIRING_BOOTSTRAP_WAIT_MAX: Duration = Duration::from_millis(2_500);
const BLUEZ_PERSIST_DIR: &str = "/var/lib/bluetooth";

/// Non-blocking handle for sending [`BtHwCommand`]s to the background BlueZ 5 D-Bus worker.
#[derive(Clone)]
pub struct BtWorkerHandle {
    tx: SyncSender<BtHwCommand>,
}

impl BtWorkerHandle {
    pub fn submit(&self, cmd: BtHwCommand) {
        if let Err(e) = self.tx.try_send(cmd) {
            eprintln!("mzdd: bluez worker command enqueue failed: {e}");
        }
    }
}

/// Spawn the background `"mzd-bt"` thread driving BlueZ 5 directly over D-Bus 1.0.
/// When `sync_on_pair_change` is true (non-Live-USB boots), flushes `/var/lib/bluetooth` via
/// `syncfs(2)` immediately on pairing/trust/remove mutations so brand-new iPhone `[LinkKey]`
/// files survive instant hard reset (`Back+Nav+Mute`) without waiting for ext4's commit timer.
pub fn spawn_bt_worker<F>(
    adapter_name: String,
    sync_on_pair_change: bool,
    stop: Arc<AtomicBool>,
    on_update: F,
) -> io::Result<(BtWorkerHandle, JoinHandle<()>)>
where
    F: Fn(BtBackendUpdate) + Send + 'static,
{
    let (tx, rx) = mpsc::sync_channel::<BtHwCommand>(64);
    let worker = DbusWorker::new(adapter_name, sync_on_pair_change, rx, stop, on_update);
    let handle = thread::Builder::new()
        .name("mzd-bt".into())
        .spawn(move || worker.run())?;
    Ok((BtWorkerHandle { tx }, handle))
}

fn dbus_socket_present() -> bool {
    DBUS_SYSTEM_SOCKET_PATHS
        .iter()
        .any(|p| Path::new(p).exists())
}

fn dbus_daemon_installed() -> bool {
    ["/usr/bin/dbus-daemon", "/bin/dbus-daemon"]
        .iter()
        .any(|p| Path::new(p).exists())
}

struct PairingIntent {
    discoverable: bool,
    pairable: bool,
    timeout_s: u16,
    requested_at: Option<Instant>,
}

impl PairingIntent {
    fn new() -> Self {
        Self {
            discoverable: false,
            pairable: false,
            timeout_s: 120,
            requested_at: None,
        }
    }

    fn request(&mut self, timeout_s: u16, now: Instant) {
        self.discoverable = true;
        self.pairable = true;
        self.timeout_s = timeout_s;
        self.requested_at = Some(now);
    }

    fn clear(&mut self) {
        self.requested_at = None;
        self.discoverable = false;
        self.pairable = false;
    }

    fn on_adapter_state(&mut self, discoverable: bool, pairable: bool) {
        if discoverable && pairable {
            self.requested_at = None;
            self.discoverable = true;
            self.pairable = true;
        } else if self.requested_at.is_none() {
            // Preserve pending StartPairing intent if a stale pre-bootstrap `(false, false)`
            // signal arrives before bootstrap completes.
            self.discoverable = discoverable;
            self.pairable = pairable;
        }
    }
}

struct DbusWorker<F: Fn(BtBackendUpdate), T: DbusTransport = UnixDbusTransport> {
    adapter_name: String,
    sync_on_pair_change: bool,
    apply_mgmt_cod: bool,
    cmd_rx: Receiver<BtHwCommand>,
    stop: Arc<AtomicBool>,
    on_update: F,
    client: Option<BluezDbusClient<T>>,
    bootstrapped: bool,
    next_connect_at: Instant,
    next_bootstrap_at: Instant,
    backoff_ms: u64,
    pairing: PairingIntent,
    pending_connect_addr: Option<String>,
    last_unavail_notice_at: Option<Instant>,
    last_bootstrap_warn_at: Option<Instant>,
}

impl<F: Fn(BtBackendUpdate), T: DbusTransport> DbusWorker<F, T> {
    fn new(
        adapter_name: String,
        sync_on_pair_change: bool,
        cmd_rx: Receiver<BtHwCommand>,
        stop: Arc<AtomicBool>,
        on_update: F,
    ) -> Self {
        let now = Instant::now();
        Self {
            adapter_name,
            sync_on_pair_change,
            apply_mgmt_cod: true,
            cmd_rx,
            stop,
            on_update,
            client: None,
            bootstrapped: false,
            next_connect_at: now,
            next_bootstrap_at: now,
            backoff_ms: 250,
            pairing: PairingIntent::new(),
            pending_connect_addr: None,
            last_unavail_notice_at: None,
            last_bootstrap_warn_at: None,
        }
    }

    fn sync_bluez_persist_now(&self, reason: &str) {
        if !self.sync_on_pair_change {
            return;
        }
        let dir = Path::new(BLUEZ_PERSIST_DIR);
        if !dir.exists() {
            return;
        }
        if let Err(e) = crate::path_a::syncfs_dir(dir) {
            eprintln!(
                "mzdd: bluez persist syncfs failed ({reason}, {}): {e}",
                dir.display()
            );
        }
    }

    fn emit(&self, update: BtBackendUpdate) {
        (self.on_update)(update);
    }

    fn bump_connect_backoff(&mut self, now: Instant) {
        self.next_connect_at = now + Duration::from_millis(self.backoff_ms);
        self.backoff_ms = (self.backoff_ms * 2).min(2_000);
    }

    fn mark_not_bootstrapped(&mut self) {
        let was_bootstrapped = self.bootstrapped;
        self.bootstrapped = false;
        if was_bootstrapped {
            self.emit(BtBackendUpdate::Ready(false));
        }
    }

    fn on_err(&mut self, ctx: &str, err: DbusError) {
        if err.is_transport_fatal() {
            eprintln!("mzdd: bluez dbus disconnected ({ctx}): {err}");
            self.client = None;
            self.mark_not_bootstrapped();
            self.bump_connect_backoff(Instant::now());
        } else {
            eprintln!("mzdd: bluez dbus warn ({ctx}): {err}");
        }
    }

    fn call_client<R>(
        &mut self,
        ctx: &str,
        f: impl FnOnce(&mut BluezDbusClient<T>) -> Result<R, DbusError>,
    ) {
        if !self.bootstrapped {
            return;
        }
        let res = match self.client.as_mut() {
            Some(c) => f(c),
            None => return,
        };
        if let Err(e) = res {
            self.on_err(ctx, e);
        }
    }

    fn clear_pending_connect(&mut self, addr: &str) {
        if self
            .pending_connect_addr
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case(addr))
        {
            self.pending_connect_addr = None;
        }
    }

    fn forward_events(&mut self, events: Vec<BluezDbusEvent>) {
        for ev in events {
            match ev {
                BluezDbusEvent::AdapterAliasChanged(alias) => {
                    self.emit(BtBackendUpdate::AdapterName(alias));
                }
                BluezDbusEvent::AdapterStateChanged {
                    discoverable,
                    pairable,
                } => {
                    self.pairing.on_adapter_state(discoverable, pairable);
                    self.emit(BtBackendUpdate::AdapterState {
                        discoverable,
                        pairable,
                    });
                }
                BluezDbusEvent::PairedDevicesChanged(devices) => {
                    if self.bootstrapped {
                        self.sync_bluez_persist_now("paired_devices_changed");
                    }
                    self.emit(BtBackendUpdate::Devices(devices));
                }
                BluezDbusEvent::DeviceConnectedChanged { address, connected } => {
                    self.emit(BtBackendUpdate::DeviceConnected { address, connected });
                }
                BluezDbusEvent::DeviceConnectFailed { address, .. } => {
                    self.emit(BtBackendUpdate::DeviceConnected {
                        address,
                        connected: false,
                    });
                }
                BluezDbusEvent::DiscoverableFailed(reason) => {
                    self.pairing.clear();
                    self.emit(BtBackendUpdate::Fault(Some(reason)));
                    self.emit(BtBackendUpdate::AdapterState {
                        discoverable: false,
                        pairable: false,
                    });
                }
                BluezDbusEvent::AgentAuthorized { device_path, .. } => {
                    // Only flush & emit DeviceAuthorized for ALREADY-paired/bonded devices
                    // (same-phone JustWorksRepairing). Brand-new pairings call
                    // `RequestConfirmation` mid-SSP BEFORE the user taps "Pair" on iPhone and
                    // authoritatively complete via `Bonded=true` -> `PairedDevicesChanged`.
                    let already_paired = self
                        .client
                        .as_ref()
                        .is_some_and(|c| c.is_device_paired_or_bonded(&device_path));
                    if already_paired {
                        if self.bootstrapped {
                            self.sync_bluez_persist_now("agent_authorized");
                        }
                        if let Some(address) = mac_from_device_path(&device_path) {
                            let name = self
                                .client
                                .as_ref()
                                .and_then(|c| c.device_name_for_path(&device_path))
                                .unwrap_or("Bluetooth Device")
                                .to_string();
                            self.emit(BtBackendUpdate::DeviceAuthorized { address, name });
                        }
                    }
                }
                BluezDbusEvent::AgentCancelled => {
                    self.emit(BtBackendUpdate::SspCancelled);
                }
                BluezDbusEvent::BluezOwnerChanged { online } => {
                    eprintln!("mzdd: bluez owner changed online={online}");
                    self.mark_not_bootstrapped();
                    if online {
                        self.next_bootstrap_at = Instant::now();
                    }
                }
                BluezDbusEvent::AdapterRemoved => {
                    eprintln!("mzdd: bluez adapter removed; marking bt_ready=false");
                    self.mark_not_bootstrapped();
                    self.next_bootstrap_at = Instant::now() + Duration::from_millis(250);
                }
            }
        }
    }

    fn on_bootstrap_ready(&mut self) {
        self.bootstrapped = true;
        self.last_bootstrap_warn_at = None;
        self.emit(BtBackendUpdate::Fault(None));
        let (adapter_path, paired_len) = self
            .client
            .as_ref()
            .map(|c| {
                (
                    c.adapter().map(|a| a.path.clone()).unwrap_or_default(),
                    c.paired_devices().len(),
                )
            })
            .unwrap_or_default();
        eprintln!(
            "mzdd: bluez ready adapter={adapter_path} alias=\"{}\" paired={paired_len}",
            self.adapter_name
        );
        // Linux `net/bluetooth/mgmt.c` drops the service-class byte of `Class = 0x200408`
        // unless a registered UUID carries `svc_hint = 0x20`. Re-register BlueZ's own PnP UUID
        // (`0x1200`) with `svc_hint = 0x20` right after adapter bootstrap so iOS BT Settings
        // discovers `Class: 0x00200408` immediately (0 fake audio UUIDs!).
        if self.apply_mgmt_cod {
            let hci_index =
                mzd_hal_mazda_gen1::linux_hw::hci_index_from_adapter_path(&adapter_path);
            match mzd_hal_mazda_gen1::linux_hw::ensure_bt_audio_service_class(hci_index) {
                Ok(cod) => eprintln!(
                    "mzdd: bluez MGMT Audio service class applied hci{hci_index} cod=0x{cod:06x}"
                ),
                Err(err) => {
                    eprintln!("mzdd: bluez MGMT Audio service class WARN hci{hci_index}: {err}")
                }
            }
        }
        if self.pairing.discoverable {
            let timeout_s = self.pairing.timeout_s;
            self.call_client("bootstrap_start_pairing", |c| {
                c.set_discoverable(true, timeout_s)
            });
        } else if self.pairing.pairable {
            self.call_client("bootstrap_pairable", |c| c.set_pairable(true));
        }
        // Drain `bootstrap_bluez()`'s initial `AdapterAliasChanged`, `PairedDevicesChanged`, and
        // `AdapterStateChanged` snapshot STRICTLY BEFORE emitting `BtBackendUpdate::Ready(true)`
        // so guests NEVER observe `bt_ready=true` with a stale empty `devices=[]` list!
        self.poll_bus();
        if self.bootstrapped {
            self.emit(BtBackendUpdate::Ready(true));
        }
        if let Some(addr) = self.pending_connect_addr.take() {
            self.handle_connect_cmd(addr);
        }
    }

    fn try_bootstrap_connected(&mut self, now: Instant) {
        if self.bootstrapped || now < self.next_bootstrap_at {
            return;
        }
        let alias = self.adapter_name.clone();
        let res = match self.client.as_mut() {
            Some(c) => {
                c.set_initial_pairing_intent(self.pairing.discoverable, self.pairing.timeout_s);
                c.bootstrap_bluez(&alias)
            }
            None => return,
        };
        let retry_ms = if self.pairing.requested_at.is_some() {
            150
        } else {
            250
        };
        match res {
            Ok(true) => self.on_bootstrap_ready(),
            Ok(false) => self.next_bootstrap_at = now + Duration::from_millis(retry_ms),
            Err(e) if e.is_transport_fatal() => self.on_err("bootstrap", e),
            Err(e) => {
                let expected_boot_wait = matches!(
                    &e,
                    DbusError::Remote { name, .. }
                        if name == "org.freedesktop.DBus.Error.ServiceUnknown"
                            || name == "org.freedesktop.DBus.Error.NameHasNoOwner"
                            || name == "org.bluez.Error.Busy"
                            || name == "org.bluez.Error.InProgress"
                            || name.starts_with("org.freedesktop.DBus.Error.Spawn.")
                );
                if !expected_boot_wait
                    && self
                        .last_bootstrap_warn_at
                        .map_or(true, |ts| ts.elapsed() >= Duration::from_secs(2))
                {
                    self.last_bootstrap_warn_at = Some(now);
                    eprintln!("mzdd: bluez bootstrap warn: {e}");
                }
                self.next_bootstrap_at = now + Duration::from_millis(retry_ms);
            }
        }
    }

    fn poll_bus(&mut self) {
        let (res, has_adapter) = match self.client.as_mut() {
            Some(c) => (c.poll(), c.adapter().is_some()),
            None => return,
        };
        match res {
            Ok(evs) => {
                self.forward_events(evs);
                if !self.bootstrapped && has_adapter {
                    self.next_bootstrap_at = Instant::now();
                }
            }
            Err(e) => self.on_err("poll", e),
        }
    }

    fn check_pending_pairing_timeout(&mut self, now: Instant) {
        let Some(t0) = self.pairing.requested_at else {
            return;
        };
        if self.bootstrapped || now.saturating_duration_since(t0) < PAIRING_BOOTSTRAP_WAIT_MAX {
            return;
        }
        self.pairing.clear();
        let reason = if self.client.is_none() {
            BT_UNAVAILABLE_FAULT
        } else if self.client.as_ref().and_then(|c| c.adapter()).is_none() {
            BT_ADAPTER_UNAVAILABLE_FAULT
        } else {
            BT_ADAPTER_NOT_READY_FAULT
        };
        eprintln!(
            "mzdd: bluez start pairing failed after {}ms: {reason}",
            now.saturating_duration_since(t0).as_millis()
        );
        self.emit(BtBackendUpdate::Fault(Some(reason.to_string())));
    }

    fn handle_connect_cmd(&mut self, address: String) {
        if self.bootstrapped && self.client.is_some() {
            self.call_client("connect", |c| c.connect_device(&address));
            self.poll_bus();
        } else {
            self.pending_connect_addr = Some(address);
        }
    }

    fn handle_cmd(&mut self, cmd: BtHwCommand) {
        match cmd {
            BtHwCommand::StartPairing { timeout_s } => {
                // Drain any pre-command D-Bus signals before applying Discoverable=true so
                // stale Discoverable=false properties cannot race with the new pairing window.
                self.poll_bus();
                self.pairing.request(timeout_s, Instant::now());
                if self.client.is_none() && !dbus_socket_present() && !dbus_daemon_installed() {
                    let should_emit = self
                        .last_unavail_notice_at
                        .map_or(true, |ts| ts.elapsed() >= Duration::from_secs(2));
                    if should_emit {
                        self.last_unavail_notice_at = Some(Instant::now());
                        eprintln!("mzdd: bluez unavailable (no system_bus_socket/dbus-daemon)");
                    }
                    self.pairing.clear();
                    self.emit(BtBackendUpdate::Fault(Some(
                        BT_UNAVAILABLE_FAULT.to_string(),
                    )));
                    self.emit(BtBackendUpdate::AdapterState {
                        discoverable: false,
                        pairable: false,
                    });
                    return;
                }
                eprintln!("mzdd: bluez start pairing timeout_s={timeout_s}");
                if self.bootstrapped && self.client.is_some() {
                    self.call_client("start_pairing", |c| c.set_discoverable(true, timeout_s));
                    self.poll_bus();
                } else {
                    let now = Instant::now();
                    self.next_connect_at = now;
                    self.next_bootstrap_at = now;
                }
            }
            BtHwCommand::CancelPairing => {
                eprintln!("mzdd: bluez cancel pairing");
                self.pairing.clear();
                self.call_client("cancel_pairing", |c| c.set_discoverable(false, 0));
                self.poll_bus();
            }
            BtHwCommand::RespondSsp { address, accepted } => {
                if accepted && is_valid_bt_mac(&address) {
                    self.call_client("respond_ssp", |c| c.set_device_trusted(&address, true));
                    if self.bootstrapped {
                        self.sync_bluez_persist_now("respond_ssp_trusted");
                    }
                }
            }
            BtHwCommand::Connect { address } => {
                if !is_valid_bt_mac(&address) {
                    return;
                }
                self.handle_connect_cmd(address);
            }
            BtHwCommand::Disconnect { address } => {
                self.clear_pending_connect(&address);
                if is_valid_bt_mac(&address) {
                    self.call_client("disconnect", |c| c.disconnect_device(&address));
                }
            }
            BtHwCommand::Forget { address } => {
                self.clear_pending_connect(&address);
                if is_valid_bt_mac(&address) {
                    self.call_client("forget", |c| c.forget_device(&address));
                    if self.bootstrapped {
                        self.sync_bluez_persist_now("forget_device");
                    }
                }
            }
            BtHwCommand::ClearAll => {
                eprintln!("mzdd: bluez clear all paired devices");
                self.pairing.clear();
                self.pending_connect_addr = None;
                if self.bootstrapped {
                    self.call_client("clear_all_discoverable", |c| c.set_discoverable(false, 0));
                    self.call_client("clear_all_pairable", |c| c.set_pairable(false));
                    self.call_client("clear_all_remove", |c| c.remove_all_devices());
                    self.sync_bluez_persist_now("clear_all_devices");
                }
                self.emit(BtBackendUpdate::Devices(Vec::new()));
                self.emit(BtBackendUpdate::Fault(None));
            }
        }
    }
}

impl<F: Fn(BtBackendUpdate)> DbusWorker<F, UnixDbusTransport> {
    fn connect_and_bootstrap(&mut self, now: Instant) {
        if self.client.is_none() && now >= self.next_connect_at {
            if dbus_socket_present() {
                match BluezDbusClient::connect_system_bus() {
                    Ok(c) => {
                        eprintln!("mzdd: bluez dbus connected unique={}", c.unique_name());
                        self.client = Some(c);
                        self.bootstrapped = false;
                        self.backoff_ms = 250;
                        self.next_bootstrap_at = now;
                    }
                    Err(e) => {
                        eprintln!("mzdd: bluez dbus connect warn: {e}");
                        self.bump_connect_backoff(now);
                    }
                }
            } else {
                self.bump_connect_backoff(now);
            }
        }
        self.try_bootstrap_connected(now);
    }

    fn run(mut self) {
        while !self.stop.load(Ordering::Relaxed) {
            let now = Instant::now();
            self.connect_and_bootstrap(now);
            self.poll_bus();
            self.check_pending_pairing_timeout(Instant::now());
            let wait = if self.client.is_some() || self.pairing.requested_at.is_some() {
                Duration::from_millis(25)
            } else {
                Duration::from_millis(200)
            };
            match self.cmd_rx.recv_timeout(wait) {
                Ok(cmd) => {
                    self.handle_cmd(cmd);
                    // Drain any immediately queued commands before returning to poll().
                    while let Ok(more) = self.cmd_rx.try_recv() {
                        self.handle_cmd(more);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    }
}
