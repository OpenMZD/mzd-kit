// SPDX-License-Identifier: GPL-3.0-or-later
//! Strictly read-only edge-change diagnostic logging for VIP reset reason (`0x0037`),
//! CAN bus status (`0x0041`, `0x0044`), power-hold ack (`0x0047`), and discrete
//! GPIO power/CAN snapshot (`0x00C0`).

use super::types::EngineStepOutput;
use crate::bus::{format_hex_bytes, VipGpioStatusSnapshot, VipPowerDiagEvent};
use crate::flight::FlightRecorder;

/// Tracks last-observed VIP power/CAN diagnostic telemetry so boot observations and
/// value-change edges log once to both the flight recorder and `power_logs` without
/// spamming on periodic frames.
#[derive(Debug, Default)]
pub(super) struct VipPowerDiagTracker {
    last_reset_reason: Option<u16>,
    last_public_can: Option<(u8, u8)>,
    last_private_can: Option<(u8, u8)>,
    last_power_hold_ack: Option<u8>,
    last_gpio_status: Option<VipGpioStatusSnapshot>,
}

const fn can_bus_state_label(state: u8) -> &'static str {
    match state {
        0 => "idle",
        1 => "active",
        2 => "sleep",
        3 => "error",
        _ => "unknown",
    }
}

impl VipPowerDiagTracker {
    pub(super) fn observe(
        &mut self,
        ev: VipPowerDiagEvent,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        let msg = match ev {
            VipPowerDiagEvent::SelfResetReason(reason) => {
                if self.last_reset_reason == Some(reason) {
                    return;
                }
                self.last_reset_reason = Some(reason);
                format!("VIP_RESET_REASON raw=0x{reason:04x}")
            }
            VipPowerDiagEvent::PublicCanStatus { state, aux } => {
                if self.last_public_can == Some((state, aux)) {
                    return;
                }
                self.last_public_can = Some((state, aux));
                format!(
                    "VIP_CAN_STATUS bus=public state={state}({}) aux=0x{aux:02x}",
                    can_bus_state_label(state)
                )
            }
            VipPowerDiagEvent::PrivateCanStatus { state, aux } => {
                if self.last_private_can == Some((state, aux)) {
                    return;
                }
                self.last_private_can = Some((state, aux));
                format!(
                    "VIP_CAN_STATUS bus=private state={state}({}) aux=0x{aux:02x}",
                    can_bus_state_label(state)
                )
            }
            VipPowerDiagEvent::PowerHoldAck(raw) => {
                if self.last_power_hold_ack == Some(raw) {
                    return;
                }
                self.last_power_hold_ack = Some(raw);
                format!("VIP_POWER_HOLD_ACK raw=0x{raw:02x}")
            }
            VipPowerDiagEvent::GpioStatus(snap) => {
                if self.last_gpio_status == Some(snap) {
                    return;
                }
                self.last_gpio_status = Some(snap);
                format!(
                    "VIP_GPIO_STATUS mic_pg={} cam_pg={} usb_pg={} rev={} usb_en={} can_inhibit={} raw={}",
                    snap.mic_pg(),
                    snap.cam_pg(),
                    snap.usb_pg(),
                    snap.reverse(),
                    snap.usb_en(),
                    snap.can_inhibit(),
                    format_hex_bytes(&snap.raw),
                )
            }
        };
        flight.record(now_ms, "power", &msg);
        out.power_logs.push(msg);
    }
}
