// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest `CmdBt*` command handlers on [`BluetoothController`].

use super::super::types::{err_ack, ok_ack, BtHwCommand, EngineStepOutput};
use super::super::BT_PAIRING_CONFIRM_TIMEOUT_MS;
use super::session::{PairingSession, RadioCoexController};
use super::{BluetoothController, BtAvailability};
use crate::flight::FlightRecorder;
#[cfg(feature = "sim")]
use mzd_protocol::BluetoothDevice;
use mzd_protocol::{AckStatus, BtPairingEndReason, HalAck, HalEvent};

impl BluetoothController {
    fn require_worker(
        &self,
        is_start_pairing: bool,
        now_ms: u64,
        flight: &mut FlightRecorder,
    ) -> Result<(), HalAck> {
        if self.availability == BtAvailability::WorkerUnavailable {
            if is_start_pairing {
                flight.record(
                    now_ms,
                    "bt",
                    "CmdBtStartPairing rejected (bluetooth worker unavailable)",
                );
            }
            return Err(err_ack(
                AckStatus::Unsupported,
                "bluetooth worker unavailable",
            ));
        }
        Ok(())
    }

    pub(in super::super) fn cmd_start_pairing(
        &mut self,
        now_ms: u64,
        coex: &mut RadioCoexController,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        if let Err(ack) = self.require_worker(true, now_ms, flight) {
            return ack;
        }
        let had_fault = self.fault.take().is_some();
        if self.is_sim_mode() {
            // Simulator mode (`mzd-vm` / `mzd-conformance`) has no live BlueZ daemon.
            self.discoverable = true;
            self.pairable = true;
            self.session = PairingSession::Active {
                deadline_ms: now_ms.saturating_add(120_000),
                remaining_s: 120,
                bonded_macs: Vec::new(),
            };
            coex.sync(true, true, now_ms, flight, out);
            out.bt_commands
                .push(BtHwCommand::StartPairing { timeout_s: 120 });
            out.hal_events.push(self.to_hal_event());
            flight.record(now_ms, "bt", "pairing started (120s, sim)");
        } else {
            // Hardware mode: NEVER fake a 120 s timer before BlueZ confirms
            // `Adapter1.Powered == true && Pairable == true && Discoverable == true`.
            self.session = PairingSession::AwaitingConfirm {
                confirm_deadline_ms: now_ms.saturating_add(BT_PAIRING_CONFIRM_TIMEOUT_MS),
                bonded_macs: Vec::new(),
            };
            coex.sync(true, true, now_ms, flight, out);
            out.bt_commands
                .push(BtHwCommand::StartPairing { timeout_s: 120 });
            if had_fault {
                out.hal_events.push(self.to_hal_event());
            }
            flight.record(now_ms, "bt", "pairing requested (awaiting BlueZ confirm)");
        }
        ok_ack("bluetooth pairing started", false)
    }

    pub(in super::super) fn cmd_cancel_pairing(
        &mut self,
        now_ms: u64,
        coex: &mut RadioCoexController,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        if let Err(ack) = self.require_worker(false, now_ms, flight) {
            return ack;
        }
        let ended_reason = match std::mem::take(&mut self.session) {
            PairingSession::Idle => None,
            PairingSession::AwaitingConfirm { bonded_macs, .. }
            | PairingSession::Active { bonded_macs, .. } => Some(if bonded_macs.is_empty() {
                BtPairingEndReason::Cancelled
            } else {
                BtPairingEndReason::Bonded
            }),
        };
        self.discoverable = false;
        self.pairable = false;
        // In hardware mode, do not optimistically wipe an active fault before BlueZ confirms
        // `CancelPairing` succeeded on a powered adapter (`PairingCleared -> Fault(None)`).
        if self.is_sim_mode() {
            self.fault = None;
        }
        coex.sync(
            self.is_pairing_active_or_pending(),
            false,
            now_ms,
            flight,
            out,
        );
        out.bt_commands.push(BtHwCommand::CancelPairing);
        out.hal_events.push(self.to_hal_event());
        if let Some(reason) = ended_reason {
            out.hal_events.push(HalEvent::BtPairingEnded { reason });
        }
        flight.record(now_ms, "bt", "pairing cancelled");
        ok_ack("bluetooth pairing cancelled", false)
    }

    pub(in super::super) fn cmd_respond_ssp(
        &mut self,
        address: String,
        accepted: bool,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        if let Err(ack) = self.require_worker(false, now_ms, flight) {
            return ack;
        }
        if address.trim().is_empty() {
            return err_ack(AckStatus::BadRequest, "bluetooth address must not be empty");
        }
        out.bt_commands
            .push(BtHwCommand::RespondSsp { address, accepted });
        if let Some((_addr, _name, _)) = self.ssp_active.take() {
            #[cfg(feature = "sim")]
            let mut bonded_ev = None;
            #[cfg(feature = "sim")]
            if self.sim_mode && accepted {
                let (addr, name) = (_addr, _name);
                let norm = addr.trim().to_ascii_uppercase();
                if let Some(existing) = self
                    .devices
                    .iter_mut()
                    .find(|d| d.address.eq_ignore_ascii_case(&addr))
                {
                    existing.connected = true;
                    existing.connecting = false;
                    let resolved_name = existing.name.clone();
                    if !norm.is_empty() && self.session.record_bonded_once(&norm) {
                        bonded_ev = Some(HalEvent::BtDeviceBonded {
                            mac: norm,
                            name: resolved_name,
                            connected: true,
                            repaired: true,
                        });
                    }
                } else {
                    self.devices.push(BluetoothDevice {
                        address: addr,
                        name: name.clone(),
                        connected: true,
                        connecting: false,
                    });
                    if !norm.is_empty() && self.session.record_bonded_once(&norm) {
                        bonded_ev = Some(HalEvent::BtDeviceBonded {
                            mac: norm,
                            name,
                            connected: true,
                            repaired: false,
                        });
                    }
                }
            }
            out.hal_events.push(HalEvent::BtSspCleared);
            out.hal_events.push(self.to_hal_event());
            #[cfg(feature = "sim")]
            if let Some(ev) = bonded_ev {
                out.hal_events.push(ev);
            }
        }
        ok_ack("ssp response handled", false)
    }

    pub(in super::super) fn cmd_connect(
        &mut self,
        address: String,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        if let Err(ack) = self.require_worker(false, now_ms, flight) {
            return ack;
        }
        if address.trim().is_empty() {
            return err_ack(AckStatus::BadRequest, "bluetooth address must not be empty");
        }
        out.bt_commands.push(BtHwCommand::Connect {
            address: address.clone(),
        });
        if self.is_sim_mode() {
            for d in &mut self.devices {
                d.connected = d.address.eq_ignore_ascii_case(&address);
                d.connecting = false;
            }
        } else {
            for d in &mut self.devices {
                if d.address.eq_ignore_ascii_case(&address) && !d.connected {
                    d.connecting = true;
                }
            }
        }
        out.hal_events.push(self.to_hal_event());
        ok_ack("bt connect requested", false)
    }

    pub(in super::super) fn cmd_disconnect(
        &mut self,
        address: String,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        if let Err(ack) = self.require_worker(false, now_ms, flight) {
            return ack;
        }
        if address.trim().is_empty() {
            return err_ack(AckStatus::BadRequest, "bluetooth address must not be empty");
        }
        out.bt_commands.push(BtHwCommand::Disconnect {
            address: address.clone(),
        });
        for d in &mut self.devices {
            if d.address.eq_ignore_ascii_case(&address) {
                d.connected = false;
                d.connecting = false;
            }
        }
        out.hal_events.push(self.to_hal_event());
        ok_ack("bt disconnect requested", false)
    }

    pub(in super::super) fn cmd_forget(
        &mut self,
        address: String,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        if let Err(ack) = self.require_worker(false, now_ms, flight) {
            return ack;
        }
        if address.trim().is_empty() {
            return err_ack(AckStatus::BadRequest, "bluetooth address must not be empty");
        }
        out.bt_commands.push(BtHwCommand::Forget {
            address: address.clone(),
        });
        self.devices
            .retain(|d| !d.address.eq_ignore_ascii_case(&address));
        out.hal_events.push(self.to_hal_event());
        ok_ack("bt device forgotten", true)
    }

    pub(in super::super) fn cmd_clear_all(
        &mut self,
        now_ms: u64,
        coex: &mut RadioCoexController,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        if let Err(ack) = self.require_worker(false, now_ms, flight) {
            return ack;
        }
        let was_open = std::mem::take(&mut self.session).is_open();
        self.devices.clear();
        self.discoverable = false;
        self.pairable = false;
        self.fault = None;
        coex.sync(
            self.is_pairing_active_or_pending(),
            false,
            now_ms,
            flight,
            out,
        );
        out.bt_commands.push(BtHwCommand::ClearAll);
        out.hal_events.push(self.to_hal_event());
        if was_open {
            out.hal_events.push(HalEvent::BtPairingEnded {
                reason: BtPairingEndReason::Cancelled,
            });
        }
        ok_ack("all bt pairings cleared", true)
    }
}
