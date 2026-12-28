// SPDX-License-Identifier: GPL-3.0-or-later
//! High-level Bluetooth MGMT probe, BD_ADDR programming, and controller settings operations.

use super::{
    BdAddr, BtMgmtError, ControllerInfo, ControllerProbe, ControllerSettingsUpdate,
    MGMT_EV_CMD_COMPLETE, MGMT_EV_CMD_STATUS, MGMT_EV_INDEX_ADDED, MGMT_EV_UNCONF_INDEX_ADDED,
    MGMT_OP_READ_CONFIG_INFO, MGMT_OP_READ_INFO, MGMT_OP_SET_CONNECTABLE,
    MGMT_OP_SET_FAST_CONNECTABLE, MGMT_OP_SET_POWERED, MGMT_OP_SET_PUBLIC_ADDRESS,
    MGMT_STATUS_INVALID_INDEX, MGMT_STATUS_REJECTED, MGMT_STATUS_SUCCESS, MgmtTransport,
    SetAddrOutcome,
};
use std::time::{Duration, Instant};

struct CmdReply {
    status: u8,
    data: Vec<u8>,
    saw_index_added: bool,
}

fn remaining_until(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

fn transact(
    transport: &mut dyn MgmtTransport,
    index: u16,
    opcode: u16,
    params: &[u8],
    deadline: Instant,
) -> Result<CmdReply, BtMgmtError> {
    transport.send_cmd(opcode, index, params)?;
    let mut saw_index_added = false;

    loop {
        let rem = remaining_until(deadline);
        let Some(frame) = transport.recv_frame(rem)? else {
            return Err(BtMgmtError::Timeout(format!(
                "timed out waiting for MGMT reply to opcode 0x{opcode:04x} on hci{index}"
            )));
        };

        if frame.event == MGMT_EV_INDEX_ADDED && frame.index == index {
            saw_index_added = true;
            continue;
        }

        if frame.index != index {
            continue;
        }

        if frame.event == MGMT_EV_CMD_COMPLETE {
            if frame.params.len() < 3 {
                return Err(BtMgmtError::Protocol(format!(
                    "short CMD_COMPLETE ({} bytes)",
                    frame.params.len()
                )));
            }
            let cmd_op = u16::from_le_bytes([frame.params[0], frame.params[1]]);
            if cmd_op != opcode {
                continue;
            }
            return Ok(CmdReply {
                status: frame.params[2],
                data: frame.params[3..].to_vec(),
                saw_index_added,
            });
        }

        if frame.event == MGMT_EV_CMD_STATUS {
            if frame.params.len() < 3 {
                return Err(BtMgmtError::Protocol(format!(
                    "short CMD_STATUS ({} bytes)",
                    frame.params.len()
                )));
            }
            let cmd_op = u16::from_le_bytes([frame.params[0], frame.params[1]]);
            if cmd_op != opcode {
                continue;
            }
            return Ok(CmdReply {
                status: frame.params[2],
                data: Vec::new(),
                saw_index_added,
            });
        }
    }
}

fn parse_read_info(data: &[u8]) -> Result<ControllerInfo, BtMgmtError> {
    // `mgmt_rp_read_info`: bdaddr(6) + version(1) + manuf(2) + supported_settings(4) + current_settings(4) = 17 B min.
    if data.len() < 17 {
        return Err(BtMgmtError::Protocol(format!(
            "READ_INFO reply too short ({} < 17 bytes)",
            data.len()
        )));
    }
    let addr_le: [u8; 6] = data[0..6].try_into().unwrap();
    let supported_settings = u32::from_le_bytes(data[9..13].try_into().unwrap());
    let current_settings = u32::from_le_bytes(data[13..17].try_into().unwrap());
    Ok(ControllerInfo {
        addr: BdAddr::from_wire_le(addr_le),
        supported_settings,
        current_settings,
    })
}

fn parse_read_config_info(data: &[u8]) -> Result<(u32, u32), BtMgmtError> {
    // `mgmt_rp_read_config_info`: manufacturer(2) + supported_options(4) + missing_options(4) = 10 B.
    if data.len() < 10 {
        return Err(BtMgmtError::Protocol(format!(
            "READ_CONFIG_INFO reply too short ({} < 10 bytes)",
            data.len()
        )));
    }
    let supported_options = u32::from_le_bytes(data[2..6].try_into().unwrap());
    let missing_options = u32::from_le_bytes(data[6..10].try_into().unwrap());
    Ok((supported_options, missing_options))
}

fn parse_settings_rsp(opcode: u16, data: &[u8]) -> Result<u32, BtMgmtError> {
    if data.len() < 4 {
        return Err(BtMgmtError::Protocol(format!(
            "MGMT opcode 0x{opcode:04x} settings reply too short ({} < 4 bytes)",
            data.len()
        )));
    }
    Ok(u32::from_le_bytes(data[0..4].try_into().unwrap()))
}

/// Probe controller `index` once (`READ_INFO`, falling back to `READ_CONFIG_INFO` when unconfigured).
pub fn probe_controller_once(
    transport: &mut dyn MgmtTransport,
    index: u16,
    deadline: Instant,
) -> Result<ControllerProbe, BtMgmtError> {
    let info_rsp = transact(transport, index, MGMT_OP_READ_INFO, &[], deadline)?;
    match info_rsp.status {
        MGMT_STATUS_SUCCESS => Ok(ControllerProbe::Configured(parse_read_info(
            &info_rsp.data,
        )?)),
        MGMT_STATUS_INVALID_INDEX => {
            let cfg_rsp = transact(transport, index, MGMT_OP_READ_CONFIG_INFO, &[], deadline)?;
            match cfg_rsp.status {
                MGMT_STATUS_SUCCESS => {
                    let (supported_options, missing_options) =
                        parse_read_config_info(&cfg_rsp.data)?;
                    Ok(ControllerProbe::Unconfigured {
                        supported_options,
                        missing_options,
                    })
                }
                MGMT_STATUS_INVALID_INDEX => Ok(ControllerProbe::Absent),
                other => Err(BtMgmtError::MgmtStatus {
                    opcode: MGMT_OP_READ_CONFIG_INFO,
                    status: other,
                }),
            }
        }
        other => Err(BtMgmtError::MgmtStatus {
            opcode: MGMT_OP_READ_INFO,
            status: other,
        }),
    }
}

/// Probe controller `index`, waiting up to `timeout` for `hci<index>` to appear if initially absent.
pub fn wait_for_controller(
    transport: &mut dyn MgmtTransport,
    index: u16,
    timeout: Duration,
) -> Result<ControllerProbe, BtMgmtError> {
    let deadline = Instant::now() + timeout;
    loop {
        let probe = probe_controller_once(transport, index, deadline)?;
        if probe != ControllerProbe::Absent {
            return Ok(probe);
        }
        let rem = remaining_until(deadline);
        if rem.is_zero() {
            return Err(BtMgmtError::Timeout(format!(
                "hci{index} did not appear within {} ms",
                timeout.as_millis()
            )));
        }
        // Wait directly on kernel MGMT_EV_INDEX_ADDED / MGMT_EV_UNCONF_INDEX_ADDED (bounded slice).
        let wait_slice = rem.min(Duration::from_millis(250));
        if let Some(frame) = transport.recv_frame(wait_slice)?
            && frame.index == index
            && matches!(
                frame.event,
                MGMT_EV_INDEX_ADDED | MGMT_EV_UNCONF_INDEX_ADDED
            )
        {
            continue;
        }
    }
}

fn send_mode_cmd(
    transport: &mut dyn MgmtTransport,
    index: u16,
    opcode: u16,
    enabled: bool,
    deadline: Instant,
) -> Result<u32, BtMgmtError> {
    let rsp = transact(transport, index, opcode, &[u8::from(enabled)], deadline)?;
    if rsp.status != MGMT_STATUS_SUCCESS {
        return Err(BtMgmtError::MgmtStatus {
            opcode,
            status: rsp.status,
        });
    }
    parse_settings_rsp(opcode, &rsp.data)
}

/// Ensure controller `index` is configured with `target` as its public BD_ADDR.
///
/// Handles all Mazda Gen-1 WL1285Q states cleanly:
/// 1. Already configured with `target` -> returns `changed = false` in a single `READ_INFO`.
/// 2. `HCI_UNCONFIGURED` (missing public BD_ADDR) -> sends `SET_PUBLIC_ADDRESS` directly (kernel
///    already closed `hci0`), waits on `MGMT_EV_INDEX_ADDED` via `poll()`, and confirms `READ_INFO`.
/// 3. Configured with mismatched BD_ADDR -> powers off (`SET_POWERED(0)` if powered, or proactive
///    `SET_POWERED(1)` -> `SET_POWERED(0)` when `!info.powered()` to defeat Linux 7.3.7's 2 s
///    post-`HCI_SETUP` `HCI_AUTO_OFF` wedge in `hci_core.c:914-921`) before `SET_PUBLIC_ADDRESS`.
pub fn ensure_public_address(
    transport: &mut dyn MgmtTransport,
    index: u16,
    target: BdAddr,
    timeout: Duration,
) -> Result<SetAddrOutcome, BtMgmtError> {
    let deadline = Instant::now() + timeout;
    let probe = wait_for_controller(transport, index, timeout)?;

    match probe {
        ControllerProbe::Configured(info) => {
            if info.addr == target {
                return Ok(SetAddrOutcome {
                    addr: target,
                    changed: false,
                    info,
                });
            }
            if info.powered() {
                let _ = send_mode_cmd(transport, index, MGMT_OP_SET_POWERED, false, deadline)?;
            } else {
                // Linux 7.3.7 2 s post-`HCI_SETUP` `HCI_AUTO_OFF` trap (`hci_core.h:1992` +
                // `hci_core.c:914-921`): while `HCI_UP && HCI_AUTO_OFF`, `READ_INFO` reports
                // `powered == false` and `set_public_address()` returns SUCCESS, but `hci_power_on()`
                // returns early without calling `set_bdaddr()`, clearing `HCI_CONFIG`, or emitting
                // `MGMT_EV_INDEX_ADDED`. Proactively toggle power on -> off first to cancel
                // `HCI_AUTO_OFF` and close `hci0` cleanly before `SET_PUBLIC_ADDRESS`.
                let _ = send_mode_cmd(transport, index, MGMT_OP_SET_POWERED, true, deadline)?;
                let _ = send_mode_cmd(transport, index, MGMT_OP_SET_POWERED, false, deadline)?;
            }
        }
        ControllerProbe::Unconfigured { .. } => {}
        ControllerProbe::Absent => {
            return Err(BtMgmtError::Timeout(format!("hci{index} not found")));
        }
    }

    let wire = target.to_wire_le();
    let mut set_rsp = transact(
        transport,
        index,
        MGMT_OP_SET_PUBLIC_ADDRESS,
        &wire,
        deadline,
    )?;

    // Defense-in-depth for concurrent power-on races between `READ_INFO` and `SET_PUBLIC_ADDRESS`:
    // if another task powered `hdev` on in the meantime, `set_public_address()` returns REJECTED.
    if set_rsp.status == MGMT_STATUS_REJECTED {
        let _ = transact(transport, index, MGMT_OP_SET_POWERED, &[1], deadline)?;
        let off_rsp = transact(transport, index, MGMT_OP_SET_POWERED, &[0], deadline)?;
        if off_rsp.status != MGMT_STATUS_SUCCESS && off_rsp.status != MGMT_STATUS_INVALID_INDEX {
            return Err(BtMgmtError::MgmtStatus {
                opcode: MGMT_OP_SET_POWERED,
                status: off_rsp.status,
            });
        }
        set_rsp = transact(
            transport,
            index,
            MGMT_OP_SET_PUBLIC_ADDRESS,
            &wire,
            deadline,
        )?;
    }

    if set_rsp.status != MGMT_STATUS_SUCCESS {
        return Err(BtMgmtError::MgmtStatus {
            opcode: MGMT_OP_SET_PUBLIC_ADDRESS,
            status: set_rsp.status,
        });
    }

    confirm_public_address(
        transport,
        index,
        target,
        set_rsp.saw_index_added,
        deadline,
        timeout,
    )
}

fn confirm_public_address(
    transport: &mut dyn MgmtTransport,
    index: u16,
    target: BdAddr,
    mut saw_index_added: bool,
    deadline: Instant,
    timeout: Duration,
) -> Result<SetAddrOutcome, BtMgmtError> {
    // Confirm configured state and verify BD_ADDR readback == target.
    // On `HCI_UNCONFIGURED` -> configured (or address change), Linux queues async `power_on`
    // (`0xFC06` set_bdaddr) and emits `MGMT_EV_INDEX_ADDED` when `READ_INFO` becomes valid.
    loop {
        let info_rsp = transact(transport, index, MGMT_OP_READ_INFO, &[], deadline)?;
        saw_index_added |= info_rsp.saw_index_added;
        match info_rsp.status {
            MGMT_STATUS_SUCCESS => {
                let info = parse_read_info(&info_rsp.data)?;
                if info.addr != target {
                    return Err(BtMgmtError::AddressMismatch {
                        expected: target,
                        actual: info.addr,
                    });
                }
                return Ok(SetAddrOutcome {
                    addr: target,
                    changed: true,
                    info,
                });
            }
            MGMT_STATUS_INVALID_INDEX => {
                let rem = remaining_until(deadline);
                if rem.is_zero() {
                    return Err(BtMgmtError::Timeout(format!(
                        "hci{index} did not finish configuring BD_ADDR {target} within {} ms",
                        timeout.as_millis()
                    )));
                }
                if !saw_index_added {
                    let wait_slice = rem.min(Duration::from_millis(250));
                    if let Some(frame) = transport.recv_frame(wait_slice)?
                        && frame.event == MGMT_EV_INDEX_ADDED
                        && frame.index == index
                    {
                        saw_index_added = true;
                    }
                } else {
                    // Already received INDEX_ADDED; wait briefly for any follow-up event before retry.
                    let _ = transport.recv_frame(rem.min(Duration::from_millis(20)))?;
                    saw_index_added = false;
                }
            }
            other => {
                return Err(BtMgmtError::MgmtStatus {
                    opcode: MGMT_OP_READ_INFO,
                    status: other,
                });
            }
        }
    }
}

/// Apply optional `--connectable`, `--fast-conn`, and `--power` settings to a configured controller.
///
/// Applies `connectable` and `fast_conn` BEFORE `power=on` so Linux's `hci_power_on` programs the
/// final scan parameters in a single HCI pass when the controller starts powered off!
pub fn apply_controller_settings(
    transport: &mut dyn MgmtTransport,
    index: u16,
    update: ControllerSettingsUpdate,
    timeout: Duration,
) -> Result<u32, BtMgmtError> {
    let deadline = Instant::now() + timeout;
    let mut current_settings = match probe_controller_once(transport, index, deadline)? {
        ControllerProbe::Configured(info) => info.current_settings,
        ControllerProbe::Unconfigured {
            missing_options, ..
        } => {
            return Err(BtMgmtError::Protocol(format!(
                "hci{index} is unconfigured (missing_opts=0x{missing_options:x}); set public address first"
            )));
        }
        ControllerProbe::Absent => {
            return Err(BtMgmtError::MgmtStatus {
                opcode: MGMT_OP_READ_INFO,
                status: MGMT_STATUS_INVALID_INDEX,
            });
        }
    };

    if let Some(connectable) = update.connectable {
        current_settings = send_mode_cmd(
            transport,
            index,
            MGMT_OP_SET_CONNECTABLE,
            connectable,
            deadline,
        )?;
    }
    if let Some(fast_conn) = update.fast_conn {
        current_settings = send_mode_cmd(
            transport,
            index,
            MGMT_OP_SET_FAST_CONNECTABLE,
            fast_conn,
            deadline,
        )?;
    }
    if let Some(power) = update.power {
        current_settings = send_mode_cmd(transport, index, MGMT_OP_SET_POWERED, power, deadline)?;
    }
    Ok(current_settings)
}
