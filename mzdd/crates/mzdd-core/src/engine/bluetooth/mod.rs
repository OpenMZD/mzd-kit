// SPDX-License-Identifier: GPL-3.0-or-later
//! Owning Bluetooth adapter/device state machine emitting `EvtBtDeviceBonded` (`0x0023`) and
//! `EvtBtPairingEnded` (`0x0024`) alongside `EvtBluetooth` (`0x000C`).

mod commands;
mod session;

pub(super) use session::RadioCoexController;

use super::types::{BtBackendUpdate, BtHwCommand, EngineStepOutput, DEFAULT_BT_ADAPTER_NAME};
use crate::flight::FlightRecorder;
use mzd_protocol::{BluetoothDevice, BtPairingEndReason, HalEvent};
use session::PairingSession;

/// Tolerance (`5 s`) when classifying an external BlueZ `Discoverable = false` close as
/// `BtPairingEndReason::TimedOut` versus `BtPairingEndReason::Cancelled`.
const EXTERNAL_CLOSE_TIMEOUT_GRACE_MS: u64 = 5_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BtAvailability {
    Bootstrapping,
    Ready,
    WorkerUnavailable,
}

/// Owns authoritative Bluetooth adapter state, paired device list, SSP prompts, and the typed
/// [`PairingSession`] lifecycle.
pub(super) struct BluetoothController {
    adapter_name: String,
    #[cfg(feature = "sim")]
    sim_mode: bool,
    availability: BtAvailability,
    discoverable: bool,
    pairable: bool,
    session: PairingSession,
    devices: Vec<BluetoothDevice>,
    fault: Option<String>,
    ssp_active: Option<(String, String, u32)>,
}

impl BluetoothController {
    pub(super) fn new(raw_name: &str, #[allow(unused_variables)] sim_mode: bool) -> Self {
        let trimmed = raw_name.trim();
        let adapter_name = if trimmed.is_empty() {
            DEFAULT_BT_ADAPTER_NAME.to_string()
        } else {
            trimmed.to_string()
        };
        #[cfg(feature = "sim")]
        let availability = if sim_mode {
            BtAvailability::Ready
        } else {
            BtAvailability::Bootstrapping
        };
        #[cfg(not(feature = "sim"))]
        let availability = BtAvailability::Bootstrapping;
        Self {
            adapter_name,
            #[cfg(feature = "sim")]
            sim_mode,
            availability,
            discoverable: false,
            pairable: false,
            session: PairingSession::Idle,
            devices: Vec::new(),
            fault: None,
            ssp_active: None,
        }
    }

    #[inline]
    pub(super) const fn is_sim_mode(&self) -> bool {
        #[cfg(feature = "sim")]
        {
            self.sim_mode
        }
        #[cfg(not(feature = "sim"))]
        {
            false
        }
    }

    #[inline]
    pub(super) fn adapter_name(&self) -> &str {
        &self.adapter_name
    }

    #[inline]
    pub(super) fn is_ready(&self) -> bool {
        self.availability == BtAvailability::Ready && self.fault.is_none()
    }

    #[inline]
    pub(super) fn is_pairing_active_or_pending(&self) -> bool {
        self.discoverable || self.pairable || self.session.is_open()
    }

    #[inline]
    pub(super) fn confirm_deadline_ms(&self) -> Option<u64> {
        self.session.confirm_deadline_ms()
    }

    #[cfg(test)]
    pub(super) fn set_confirm_deadline_for_test(&mut self, deadline_ms: Option<u64>) {
        self.session = match deadline_ms {
            Some(dl) => PairingSession::AwaitingConfirm {
                confirm_deadline_ms: dl,
                bonded_macs: Vec::new(),
            },
            None => PairingSession::Idle,
        };
    }

    pub(super) fn mark_worker_unavailable(&mut self, reason: &str) {
        self.availability = BtAvailability::WorkerUnavailable;
        self.fault = Some(reason.to_string());
    }

    pub(super) fn to_hal_event(&self) -> HalEvent {
        HalEvent::Bluetooth {
            adapter_name: self.adapter_name.clone(),
            discoverable: self.discoverable,
            remaining_s: self.session.remaining_s(),
            pairable: self.pairable,
            bt_ready: self.is_ready(),
            devices: self.devices.clone(),
            fault: self.fault.clone(),
        }
    }

    #[cfg(feature = "sim")]
    pub(super) fn sim_set_devices(
        &mut self,
        devices: Vec<BluetoothDevice>,
        out: &mut EngineStepOutput,
    ) {
        let mut newly_bonded = Vec::new();
        if self.session.is_open() {
            for d in &devices {
                let norm = d.address.trim().to_ascii_uppercase();
                if !norm.is_empty()
                    && !self
                        .devices
                        .iter()
                        .any(|p| p.address.eq_ignore_ascii_case(&norm))
                    && self.session.record_bonded_once(&norm)
                {
                    newly_bonded.push((norm, d.name.clone(), d.connected));
                }
            }
        }
        self.devices = devices;
        out.hal_events.push(self.to_hal_event());
        for (mac, name, connected) in newly_bonded {
            out.hal_events.push(HalEvent::BtDeviceBonded {
                mac,
                name,
                connected,
                repaired: false,
            });
        }
    }

    #[cfg(feature = "sim")]
    pub(super) fn sim_inject_ssp(
        &mut self,
        address: String,
        name: String,
        passkey: u32,
        clear: bool,
        out: &mut EngineStepOutput,
    ) {
        if clear {
            self.ssp_active = None;
            out.hal_events.push(HalEvent::BtSspCleared);
        } else {
            self.ssp_active = Some((address.clone(), name.clone(), passkey));
            out.hal_events.push(HalEvent::BtSspRequest {
                address,
                name,
                passkey,
            });
        }
    }

    fn handle_adapter_state(
        &mut self,
        discoverable: bool,
        pairable: bool,
        now_ms: u64,
        coex: &mut RadioCoexController,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        let mut changed = false;
        let mut ended_reason: Option<BtPairingEndReason> = None;
        let was_pending = matches!(self.session, PairingSession::AwaitingConfirm { .. });
        let confirmed_on = discoverable && pairable;

        if confirmed_on {
            if self.fault.take().is_some() {
                changed = true;
            }
            let needs_arm = !self.discoverable
                || was_pending
                || !matches!(self.session, PairingSession::Active { .. });
            if needs_arm {
                let bonded_macs = match std::mem::take(&mut self.session) {
                    PairingSession::AwaitingConfirm { bonded_macs, .. }
                    | PairingSession::Active { bonded_macs, .. } => bonded_macs,
                    PairingSession::Idle => Vec::new(),
                };
                self.session = PairingSession::Active {
                    deadline_ms: now_ms.saturating_add(120_000),
                    remaining_s: 120,
                    bonded_macs,
                };
                changed = true;
                flight.record(now_ms, "bt", "pairing confirmed discoverable (120s)");
            }
        } else if !discoverable && !was_pending {
            if let PairingSession::Active {
                deadline_ms,
                remaining_s,
                bonded_macs,
                ..
            } = std::mem::take(&mut self.session)
            {
                if remaining_s != 0 {
                    changed = true;
                }
                let reason = if !bonded_macs.is_empty() {
                    BtPairingEndReason::Bonded
                } else if now_ms.saturating_add(EXTERNAL_CLOSE_TIMEOUT_GRACE_MS) >= deadline_ms {
                    BtPairingEndReason::TimedOut
                } else {
                    BtPairingEndReason::Cancelled
                };
                ended_reason = Some(reason);
            }
        }

        // Ignore stale pre-command `(false, false)` adapter snapshots while `BtStartPairing`
        // is awaiting BlueZ confirmation; real failures deliver `BtBackendUpdate::Fault` or
        // hit the 8 s confirmation deadline cleanly.
        if !(was_pending && !discoverable && !pairable) {
            if self.discoverable != discoverable {
                self.discoverable = discoverable;
                changed = true;
            }
            if self.pairable != pairable {
                self.pairable = pairable;
                changed = true;
            }
        }
        coex.sync(
            self.is_pairing_active_or_pending(),
            confirmed_on && was_pending,
            now_ms,
            flight,
            out,
        );
        if changed {
            out.hal_events.push(self.to_hal_event());
        }
        if let Some(reason) = ended_reason {
            flight.record(now_ms, "bt", &format!("pairing ended reason={reason:?}"));
            out.hal_events.push(HalEvent::BtPairingEnded { reason });
        }
    }

    fn handle_devices(
        &mut self,
        mut devices: Vec<BluetoothDevice>,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        let suppress_initial_hydration = self.availability == BtAvailability::Bootstrapping;
        let mut newly_bonded = Vec::new();
        for d in &mut devices {
            let prev = self
                .devices
                .iter()
                .find(|p| p.address.eq_ignore_ascii_case(&d.address));
            if let Some(prev) = prev {
                if !d.connected {
                    d.connecting = prev.connecting;
                } else {
                    d.connecting = false;
                }
            } else {
                if d.connected {
                    d.connecting = false;
                }
                if !suppress_initial_hydration {
                    let norm = d.address.trim().to_ascii_uppercase();
                    if !norm.is_empty() && self.session.record_bonded_once(&norm) {
                        newly_bonded.push((norm, d.name.clone(), d.connected));
                    }
                }
            }
        }
        if self.devices != devices {
            self.devices = devices;
            out.hal_events.push(self.to_hal_event());
        }
        for (mac, name, connected) in newly_bonded {
            flight.record(
                now_ms,
                "bt",
                &format!("device bonded addr={mac} connected={connected} repaired=false"),
            );
            out.hal_events.push(HalEvent::BtDeviceBonded {
                mac,
                name,
                connected,
                repaired: false,
            });
        }
    }

    fn handle_device_authorized(
        &mut self,
        address: &str,
        name: &str,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        // Only update & emit for devices ALREADY in `self.devices` (same-phone re-pairing
        // via `JustWorksRepairing`). Never push unbonded/unknown MACs on `Agent1` calls,
        // because `RequestConfirmation` fires mid-SSP BEFORE the user accepts on iPhone!
        let norm = address.trim().to_ascii_uppercase();
        if norm.is_empty() {
            return;
        }
        let Some(existing) = self
            .devices
            .iter_mut()
            .find(|d| d.address.eq_ignore_ascii_case(&norm))
        else {
            return;
        };
        let trimmed = name.trim();
        if existing.name == "Bluetooth Device"
            && !trimmed.is_empty()
            && trimmed != "Bluetooth Device"
        {
            existing.name = trimmed.to_string();
        }
        existing.connected = true;
        existing.connecting = false;
        if self.availability == BtAvailability::Ready {
            self.fault = None;
        }
        let resolved_name = existing.name.clone();
        flight.record(
            now_ms,
            "bt",
            &format!("agent re-authorized paired addr={norm}"),
        );
        // Always emit a fresh HalEvent::Bluetooth (even when `norm` was already
        // listed) so Layer-2 Guests observe same-phone re-pairing immediately.
        out.hal_events.push(self.to_hal_event());
        if self.session.record_bonded_once(&norm) {
            flight.record(
                now_ms,
                "bt",
                &format!("device bonded addr={norm} connected=true repaired=true"),
            );
            out.hal_events.push(HalEvent::BtDeviceBonded {
                mac: norm,
                name: resolved_name,
                connected: true,
                repaired: true,
            });
        }
    }

    fn handle_fault(
        &mut self,
        fault: Option<String>,
        now_ms: u64,
        coex: &mut RadioCoexController,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        let mut changed = self.fault != fault;
        let mut ended_by_fault = false;
        if fault.is_some() && self.is_pairing_active_or_pending() {
            ended_by_fault = std::mem::take(&mut self.session).is_open();
            self.discoverable = false;
            self.pairable = false;
            coex.sync(
                self.is_pairing_active_or_pending(),
                false,
                now_ms,
                flight,
                out,
            );
            changed = true;
        }
        if let Some(ref reason) = fault {
            flight.record(now_ms, "bt", &format!("fault: {reason}"));
        }
        self.fault = fault;
        if changed {
            out.hal_events.push(self.to_hal_event());
        }
        if ended_by_fault {
            out.hal_events.push(HalEvent::BtPairingEnded {
                reason: BtPairingEndReason::Fault,
            });
        }
    }

    pub(super) fn on_backend_update(
        &mut self,
        update: BtBackendUpdate,
        now_ms: u64,
        coex: &mut RadioCoexController,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        match update {
            BtBackendUpdate::AdapterName(name) => {
                let trimmed = name.trim();
                if !trimmed.is_empty() && self.adapter_name != trimmed {
                    self.adapter_name = trimmed.to_string();
                    out.hal_events.push(self.to_hal_event());
                }
            }
            BtBackendUpdate::AdapterState {
                discoverable,
                pairable,
            } => self.handle_adapter_state(discoverable, pairable, now_ms, coex, flight, out),
            BtBackendUpdate::Devices(devices) => self.handle_devices(devices, now_ms, flight, out),
            BtBackendUpdate::DeviceConnected { address, connected } => {
                let mut changed = false;
                if connected
                    && self.availability == BtAvailability::Ready
                    && self.fault.take().is_some()
                {
                    changed = true;
                }
                for d in &mut self.devices {
                    if d.address.eq_ignore_ascii_case(&address)
                        && (d.connected != connected || d.connecting)
                    {
                        d.connected = connected;
                        d.connecting = false;
                        changed = true;
                    }
                }
                if changed {
                    out.hal_events.push(self.to_hal_event());
                }
            }
            BtBackendUpdate::DeviceAuthorized { address, name } => {
                self.handle_device_authorized(&address, &name, now_ms, flight, out);
            }
            BtBackendUpdate::SspRequested {
                address,
                name,
                passkey,
            } => {
                self.ssp_active = Some((address.clone(), name.clone(), passkey));
                out.hal_events.push(HalEvent::BtSspRequest {
                    address,
                    name,
                    passkey,
                });
            }
            BtBackendUpdate::SspCancelled => {
                if self.ssp_active.take().is_some() {
                    out.hal_events.push(HalEvent::BtSspCleared);
                }
            }
            BtBackendUpdate::Fault(fault) => self.handle_fault(fault, now_ms, coex, flight, out),
            BtBackendUpdate::Ready(ready) => {
                let prev_effective = self.is_ready();
                if self.availability != BtAvailability::WorkerUnavailable {
                    self.availability = if ready {
                        BtAvailability::Ready
                    } else {
                        BtAvailability::Bootstrapping
                    };
                }
                if self.is_ready() != prev_effective {
                    flight.record(
                        now_ms,
                        "bt",
                        &format!("bluez ready={ready} effective_bt_ready={}", self.is_ready()),
                    );
                    out.hal_events.push(self.to_hal_event());
                }
            }
        }
    }

    pub(super) fn tick(
        &mut self,
        now_ms: u64,
        coex: &mut RadioCoexController,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        match &mut self.session {
            PairingSession::Idle => {}
            PairingSession::AwaitingConfirm {
                confirm_deadline_ms,
                ..
            } => {
                if now_ms >= *confirm_deadline_ms {
                    self.session = PairingSession::Idle;
                    self.discoverable = false;
                    self.pairable = false;
                    self.fault = Some("Bluetooth adapter unavailable".to_string());
                    coex.sync(
                        self.is_pairing_active_or_pending(),
                        false,
                        now_ms,
                        flight,
                        out,
                    );
                    out.bt_commands.push(BtHwCommand::CancelPairing);
                    out.hal_events.push(self.to_hal_event());
                    out.hal_events.push(HalEvent::BtPairingEnded {
                        reason: BtPairingEndReason::Fault,
                    });
                    flight.record(
                        now_ms,
                        "bt",
                        "pairing confirm timed out (8s): adapter not discoverable",
                    );
                }
            }
            PairingSession::Active {
                deadline_ms,
                remaining_s,
                ..
            } => {
                if now_ms >= *deadline_ms {
                    let had_bonded = match std::mem::take(&mut self.session) {
                        PairingSession::Active { bonded_macs, .. } => !bonded_macs.is_empty(),
                        _ => false,
                    };
                    self.discoverable = false;
                    self.pairable = false;
                    coex.sync(
                        self.is_pairing_active_or_pending(),
                        false,
                        now_ms,
                        flight,
                        out,
                    );
                    out.bt_commands.push(BtHwCommand::CancelPairing);
                    out.hal_events.push(self.to_hal_event());
                    let reason = if had_bonded {
                        BtPairingEndReason::Bonded
                    } else {
                        BtPairingEndReason::TimedOut
                    };
                    out.hal_events.push(HalEvent::BtPairingEnded { reason });
                } else {
                    let rem_s = (deadline_ms.saturating_sub(now_ms) / 1_000) as u16;
                    if rem_s != *remaining_s {
                        *remaining_s = rem_s;
                        out.hal_events.push(self.to_hal_event());
                    }
                }
            }
        }
    }
}
