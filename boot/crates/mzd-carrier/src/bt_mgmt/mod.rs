// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-`libc` Linux Bluetooth Management (MGMT) socket client (`AF_BLUETOOTH`, `HCI_CHANNEL_CONTROL`).
//!
//! Replaces `btmgmt` + `libreadline` + `libtinfo` (`-444 KiB`) and `/init`'s `mkfifo` shell wrapper
//! with a `<2 ms`, non-blocking (`poll()`-bounded) native subcommand in `mzd-carrier`:
//! - Programs `HCI_UNCONFIGURED` TI WL1285Q public BD_ADDR (`MGMT_OP_SET_PUBLIC_ADDRESS = 0x0039`),
//!   automatically recovering from the 2 s post-`HCI_SETUP` `HCI_AUTO_OFF` `REJECTED` window and
//!   waiting on `MGMT_EV_INDEX_ADDED (0x0004)` via `poll()` (zero sleep loops).
//! - Configures `powered` (`0x0005`), `connectable` (`0x0007`), and `fast_connectable` (`0x0008`).
//!
//! All protocol constants, struct layouts, and state transitions are verified directly against
//! Linux 7.3.7 `include/net/bluetooth/{mgmt.h,hci_sock.h}` and `net/bluetooth/mgmt.c`.

mod ops;
mod transport;

pub use ops::{
    apply_controller_settings, ensure_public_address, probe_controller_once, wait_for_controller,
};
#[cfg(target_os = "linux")]
pub use transport::LinuxMgmtSocket;
pub use transport::{MockMgmtTransport, open_native_mgmt};

use std::fmt;
use std::time::Duration;

/// Linux `AF_BLUETOOTH` socket family (`include/linux/socket.h`).
pub const AF_BLUETOOTH: i32 = 31;
/// Linux `BTPROTO_HCI` protocol (`include/net/bluetooth/bluetooth.h`).
pub const BTPROTO_HCI: i32 = 1;
/// `HCI_DEV_NONE` index for binding a MGMT control socket (`include/net/bluetooth/hci_sock.h`).
pub const HCI_DEV_NONE: u16 = 0xffff;
/// `HCI_CHANNEL_CONTROL` channel for Bluetooth MGMT API (`include/net/bluetooth/hci_sock.h`).
pub const HCI_CHANNEL_CONTROL: u16 = 3;

/// Fixed 6-byte MGMT wire header size (`opcode: u16, index: u16, len: u16`, little-endian).
pub const MGMT_HDR_SIZE: usize = 6;
/// Maximum MGMT command parameter length this client ever sends (6-byte `bdaddr`).
const MAX_CMD_PARAM_BYTES: usize = 32;

/// MGMT opcodes (`include/net/bluetooth/mgmt.h`, Linux 7.3.7).
pub const MGMT_OP_READ_INFO: u16 = 0x0004;
pub const MGMT_OP_SET_POWERED: u16 = 0x0005;
pub const MGMT_OP_SET_CONNECTABLE: u16 = 0x0007;
pub const MGMT_OP_SET_FAST_CONNECTABLE: u16 = 0x0008;
pub const MGMT_OP_READ_CONFIG_INFO: u16 = 0x0037;
pub const MGMT_OP_SET_PUBLIC_ADDRESS: u16 = 0x0039;

/// MGMT events (`include/net/bluetooth/mgmt.h`, Linux 7.3.7).
pub const MGMT_EV_CMD_COMPLETE: u16 = 0x0001;
pub const MGMT_EV_CMD_STATUS: u16 = 0x0002;
pub const MGMT_EV_INDEX_ADDED: u16 = 0x0004;
pub const MGMT_EV_UNCONF_INDEX_ADDED: u16 = 0x001d;

/// MGMT status codes (`include/net/bluetooth/mgmt.h`, Linux 7.3.7).
pub const MGMT_STATUS_SUCCESS: u8 = 0x00;
pub const MGMT_STATUS_REJECTED: u8 = 0x0b;
pub const MGMT_STATUS_NOT_SUPPORTED: u8 = 0x0c;
pub const MGMT_STATUS_INVALID_PARAMS: u8 = 0x0d;
pub const MGMT_STATUS_INVALID_INDEX: u8 = 0x11;

/// MGMT controller setting bitmasks (`include/net/bluetooth/mgmt.h`, Linux 7.3.7).
pub const MGMT_SETTING_POWERED: u32 = 1 << 0;
pub const MGMT_SETTING_CONNECTABLE: u32 = 1 << 1;
pub const MGMT_SETTING_FAST_CONNECTABLE: u32 = 1 << 2;

/// MGMT controller configuration option bitmasks (`include/net/bluetooth/mgmt.h`, Linux 7.3.7).
pub const MGMT_OPTION_EXTERNAL_CONFIG: u32 = 1 << 0;
pub const MGMT_OPTION_PUBLIC_ADDRESS: u32 = 1 << 1;

/// Default timeout for MGMT commands and `HCI_UNCONFIGURED` -> `MGMT_EV_INDEX_ADDED` wait.
pub const DEFAULT_BT_TIMEOUT_MS: u64 = 3000;
/// Maximum accepted `--timeout-ms` value (60 seconds; prevents overflow / accidental infinite hang).
pub const MAX_BT_TIMEOUT_MS: u64 = 60_000;

/// Bluetooth device address (`XX:XX:XX:XX:XX:XX`), stored in canonical human MSB-first order.
///
/// Linux Bluetooth HCI/MGMT carries `bdaddr_t` in **little-endian** wire order
/// (`"AA:BB:CC:DD:EE:FF"` -> `[0xFF, 0xEE, 0xDD, 0xCC, 0xBB, 0xAA]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BdAddr([u8; 6]);

impl BdAddr {
    /// Parse a colon-separated MAC (`XX:XX:XX:XX:XX:XX`), rejecting malformed strings and
    /// `00:00:00:00:00:00` (`BDADDR_ANY`, rejected by Linux `set_public_address()`).
    pub fn parse(raw: &str) -> Result<Self, BtMgmtError> {
        let s = raw.trim();
        let parts: Vec<&str> = s.split(':').collect();
        if parts.len() != 6 {
            return Err(BtMgmtError::InvalidAddress(format!(
                "expected 6 colon-separated hex octets (XX:XX:XX:XX:XX:XX), got {s:?}"
            )));
        }
        let mut bytes = [0u8; 6];
        for (slot, part) in bytes.iter_mut().zip(parts.iter()) {
            if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(BtMgmtError::InvalidAddress(format!(
                    "invalid hex octet {part:?} in {s:?}"
                )));
            }
            *slot = u8::from_str_radix(part, 16)
                .map_err(|_| BtMgmtError::InvalidAddress(format!("invalid hex octet {part:?}")))?;
        }
        let addr = Self(bytes);
        if addr.is_zero() {
            return Err(BtMgmtError::InvalidAddress(
                "refusing all-zero BDADDR_ANY (00:00:00:00:00:00)".to_string(),
            ));
        }
        Ok(addr)
    }

    /// Construct from the 6-byte little-endian `bdaddr_t` wire representation.
    pub const fn from_wire_le(le: [u8; 6]) -> Self {
        Self([le[5], le[4], le[3], le[2], le[1], le[0]])
    }

    /// Convert into the 6-byte little-endian `bdaddr_t` wire representation.
    pub const fn to_wire_le(self) -> [u8; 6] {
        [
            self.0[5], self.0[4], self.0[3], self.0[2], self.0[1], self.0[0],
        ]
    }

    /// Return `true` if all 6 octets are `0x00` (`BDADDR_ANY`).
    pub const fn is_zero(self) -> bool {
        self.0[0] == 0
            && self.0[1] == 0
            && self.0[2] == 0
            && self.0[3] == 0
            && self.0[4] == 0
            && self.0[5] == 0
    }

    pub const fn octets(self) -> [u8; 6] {
        self.0
    }
}

impl fmt::Display for BdAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            self.0[0], self.0[1], self.0[2], self.0[3], self.0[4], self.0[5]
        )
    }
}

/// Decoded controller status from `MGMT_OP_READ_INFO`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControllerInfo {
    pub addr: BdAddr,
    pub supported_settings: u32,
    pub current_settings: u32,
}

impl ControllerInfo {
    pub const fn powered(self) -> bool {
        (self.current_settings & MGMT_SETTING_POWERED) != 0
    }

    pub const fn connectable(self) -> bool {
        (self.current_settings & MGMT_SETTING_CONNECTABLE) != 0
    }

    pub const fn fast_connectable(self) -> bool {
        (self.current_settings & MGMT_SETTING_FAST_CONNECTABLE) != 0
    }
}

/// Snapshot returned by probing controller `index`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControllerProbe {
    Configured(ControllerInfo),
    Unconfigured {
        supported_options: u32,
        missing_options: u32,
    },
    Absent,
}

/// Optional controller radio settings requested on `bt-addr`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ControllerSettingsUpdate {
    pub power: Option<bool>,
    pub connectable: Option<bool>,
    pub fast_conn: Option<bool>,
}

impl ControllerSettingsUpdate {
    pub const fn is_empty(self) -> bool {
        self.power.is_none() && self.connectable.is_none() && self.fast_conn.is_none()
    }
}

/// Result of `ensure_public_address()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetAddrOutcome {
    pub addr: BdAddr,
    pub changed: bool,
    pub info: ControllerInfo,
}

/// Raw decoded MGMT event frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MgmtFrame {
    pub event: u16,
    pub index: u16,
    pub params: Vec<u8>,
}

/// Errors produced by Bluetooth MGMT operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BtMgmtError {
    InvalidAddress(String),
    UnsupportedHost(String),
    Io(String),
    Timeout(String),
    Protocol(String),
    MgmtStatus { opcode: u16, status: u8 },
    AddressMismatch { expected: BdAddr, actual: BdAddr },
}

impl fmt::Display for BtMgmtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidAddress(s) => write!(f, "invalid Bluetooth address: {s}"),
            Self::UnsupportedHost(s) => write!(f, "unsupported host platform: {s}"),
            Self::Io(s) => write!(f, "MGMT socket I/O error: {s}"),
            Self::Timeout(s) => write!(f, "MGMT timeout: {s}"),
            Self::Protocol(s) => write!(f, "malformed MGMT response: {s}"),
            Self::MgmtStatus { opcode, status } => write!(
                f,
                "MGMT command 0x{opcode:04x} failed with status 0x{status:02x} ({})",
                mgmt_status_name(*status)
            ),
            Self::AddressMismatch { expected, actual } => write!(
                f,
                "controller reported BD_ADDR {actual} after setting {expected}"
            ),
        }
    }
}

impl std::error::Error for BtMgmtError {}

/// Human-readable name for common Linux Bluetooth MGMT status codes.
pub const fn mgmt_status_name(status: u8) -> &'static str {
    match status {
        0x00 => "Success",
        0x01 => "Unknown Command",
        0x02 => "Not Connected",
        0x03 => "Failed",
        0x04 => "Connect Failed",
        0x05 => "Auth Failed",
        0x06 => "Not Paired",
        0x07 => "No Resources",
        0x08 => "Timeout",
        0x09 => "Already Connected",
        0x0a => "Busy",
        0x0b => "Rejected",
        0x0c => "Not Supported",
        0x0d => "Invalid Params",
        0x0e => "Disconnected",
        0x0f => "Not Powered",
        0x10 => "Cancelled",
        0x11 => "Invalid Index",
        0x12 => "RFKilled",
        0x13 => "Already Paired",
        0x14 => "Permission Denied",
        _ => "Unknown",
    }
}

/// Testable transport boundary over a Bluetooth MGMT socket.
pub trait MgmtTransport {
    fn send_cmd(&mut self, opcode: u16, index: u16, params: &[u8]) -> Result<(), BtMgmtError>;
    /// Receive the next MGMT event frame, returning `Ok(None)` if `timeout` elapses first.
    fn recv_frame(&mut self, timeout: Duration) -> Result<Option<MgmtFrame>, BtMgmtError>;
}

/// Encode a 6-byte MGMT command header + payload into a wire packet.
pub fn encode_mgmt_cmd(opcode: u16, index: u16, params: &[u8]) -> Result<Vec<u8>, BtMgmtError> {
    if params.len() > MAX_CMD_PARAM_BYTES {
        return Err(BtMgmtError::Protocol(format!(
            "MGMT command 0x{opcode:04x} param len {} exceeds {MAX_CMD_PARAM_BYTES}",
            params.len()
        )));
    }
    let mut pkt = Vec::with_capacity(MGMT_HDR_SIZE + params.len());
    pkt.extend_from_slice(&opcode.to_le_bytes());
    pkt.extend_from_slice(&index.to_le_bytes());
    pkt.extend_from_slice(&(params.len() as u16).to_le_bytes());
    pkt.extend_from_slice(params);
    Ok(pkt)
}

/// Decode a raw MGMT event frame received from the kernel.
pub fn decode_mgmt_frame(raw: &[u8]) -> Result<MgmtFrame, BtMgmtError> {
    if raw.len() < MGMT_HDR_SIZE {
        return Err(BtMgmtError::Protocol(format!(
            "short MGMT frame ({} < {MGMT_HDR_SIZE} bytes)",
            raw.len()
        )));
    }
    let event = u16::from_le_bytes([raw[0], raw[1]]);
    let index = u16::from_le_bytes([raw[2], raw[3]]);
    let param_len = u16::from_le_bytes([raw[4], raw[5]]) as usize;
    if raw.len() < MGMT_HDR_SIZE + param_len {
        return Err(BtMgmtError::Protocol(format!(
            "truncated MGMT event 0x{event:04x}: declared {param_len} param bytes, got {}",
            raw.len() - MGMT_HDR_SIZE
        )));
    }
    Ok(MgmtFrame {
        event,
        index,
        params: raw[MGMT_HDR_SIZE..MGMT_HDR_SIZE + param_len].to_vec(),
    })
}

/// Validate the non-negative byte count returned by `write(2)` on a Linux Bluetooth MGMT
/// (`HCI_CHANNEL_CONTROL`) socket.
///
/// Linux `net/bluetooth/hci_sock.c:hci_mgmt_cmd()` returns `skb->len` on normal dispatch, OR
/// `0` when early-rejecting a command via `mgmt_cmd_status()` (for example `MGMT_OP_READ_INFO`
/// on an `HCI_UNCONFIGURED`, `HCI_SETUP`, `HCI_CONFIG`, or absent controller), after queuing
/// the `MGMT_EV_CMD_STATUS` reply frame onto the socket. Both `0` and `expected` are therefore
/// valid Linux kernel write completions (matching BlueZ `src/shared/mgmt.c`).
pub fn validate_mgmt_write_len(written: isize, expected: usize) -> Result<(), BtMgmtError> {
    if written == 0 || (written > 0 && (written as usize) == expected) {
        return Ok(());
    }
    Err(BtMgmtError::Io(format!(
        "short MGMT write ({written} != {expected} bytes)"
    )))
}
