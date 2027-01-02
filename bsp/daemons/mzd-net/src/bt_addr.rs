// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-`libc` Linux Bluetooth Management (MGMT) public BD_ADDR programmer
//! (`AF_BLUETOOTH`, `HCI_CHANNEL_CONTROL`).
//!
//! Programs `HCI_UNCONFIGURED` TI WL1285Q public BD_ADDR (`MGMT_OP_SET_PUBLIC_ADDRESS = 0x0039`),
//! recovering from Linux 7.3.7's 2 s post-`HCI_SETUP` `HCI_AUTO_OFF` window and waiting on
//! `MGMT_EV_INDEX_ADDED (0x0004)` via `poll()`.

use std::fmt;
use std::time::Duration;

#[cfg(target_os = "linux")]
use std::time::Instant;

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
const MAX_CMD_PARAM_BYTES: usize = 32;

/// MGMT opcodes (`include/net/bluetooth/mgmt.h`, Linux 7.3.7).
pub const MGMT_OP_READ_INFO: u16 = 0x0004;
pub const MGMT_OP_SET_POWERED: u16 = 0x0005;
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
pub const MGMT_STATUS_INVALID_INDEX: u8 = 0x11;

/// `MGMT_SETTING_POWERED` bitmask (`include/net/bluetooth/mgmt.h`).
pub const MGMT_SETTING_POWERED: u32 = 1 << 0;

/// Bluetooth device address (`XX:XX:XX:XX:XX:XX`), stored in canonical human MSB-first order.
///
/// Linux Bluetooth HCI/MGMT carries `bdaddr_t` in little-endian wire order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BdAddr([u8; 6]);

impl BdAddr {
    /// Parse a colon-separated MAC (`XX:XX:XX:XX:XX:XX`), rejecting malformed strings and
    /// `00:00:00:00:00:00` (`BDADDR_ANY`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        let s = raw.trim();
        let parts: Vec<&str> = s.split(':').collect();
        if parts.len() != 6 {
            return Err(format!(
                "invalid Bluetooth address: expected 6 colon-separated hex octets, got {s:?}"
            ));
        }
        let mut bytes = [0u8; 6];
        for (slot, part) in bytes.iter_mut().zip(parts.iter()) {
            if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!("invalid hex octet {part:?} in {s:?}"));
            }
            *slot =
                u8::from_str_radix(part, 16).map_err(|_| format!("invalid hex octet {part:?}"))?;
        }
        let addr = Self(bytes);
        if addr.is_zero() {
            return Err("refusing all-zero BDADDR_ANY (00:00:00:00:00:00)".to_string());
        }
        Ok(addr)
    }

    pub const fn from_wire_le(le: [u8; 6]) -> Self {
        Self([le[5], le[4], le[3], le[2], le[1], le[0]])
    }

    pub const fn to_wire_le(self) -> [u8; 6] {
        [
            self.0[5], self.0[4], self.0[3], self.0[2], self.0[1], self.0[0],
        ]
    }

    pub const fn is_zero(self) -> bool {
        self.0[0] == 0
            && self.0[1] == 0
            && self.0[2] == 0
            && self.0[3] == 0
            && self.0[4] == 0
            && self.0[5] == 0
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

/// Raw decoded MGMT event frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MgmtFrame {
    pub event: u16,
    pub index: u16,
    pub params: Vec<u8>,
}

/// Encode a 6-byte MGMT command header + payload into a wire packet.
pub fn encode_mgmt_cmd(opcode: u16, index: u16, params: &[u8]) -> Result<Vec<u8>, String> {
    if params.len() > MAX_CMD_PARAM_BYTES {
        return Err(format!(
            "MGMT command 0x{opcode:04x} param len {} exceeds {MAX_CMD_PARAM_BYTES}",
            params.len()
        ));
    }
    let mut pkt = Vec::with_capacity(MGMT_HDR_SIZE + params.len());
    pkt.extend_from_slice(&opcode.to_le_bytes());
    pkt.extend_from_slice(&index.to_le_bytes());
    pkt.extend_from_slice(&(params.len() as u16).to_le_bytes());
    pkt.extend_from_slice(params);
    Ok(pkt)
}

/// Decode a raw MGMT event frame received from the kernel.
pub fn decode_mgmt_frame(raw: &[u8]) -> Result<MgmtFrame, String> {
    if raw.len() < MGMT_HDR_SIZE {
        return Err(format!(
            "short MGMT frame ({} < {MGMT_HDR_SIZE} bytes)",
            raw.len()
        ));
    }
    let event = u16::from_le_bytes([raw[0], raw[1]]);
    let index = u16::from_le_bytes([raw[2], raw[3]]);
    let param_len = u16::from_le_bytes([raw[4], raw[5]]) as usize;
    if raw.len() < MGMT_HDR_SIZE + param_len {
        return Err(format!(
            "truncated MGMT event 0x{event:04x}: declared {param_len} param bytes, got {}",
            raw.len() - MGMT_HDR_SIZE
        ));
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
/// on an `HCI_UNCONFIGURED`, `HCI_SETUP`, `HCI_CONFIG`, or absent controller) after queuing
/// the `MGMT_EV_CMD_STATUS` reply frame onto the socket.
pub fn validate_mgmt_write_len(written: isize, expected: usize) -> Result<(), String> {
    if written == 0 || (written > 0 && (written as usize) == expected) {
        return Ok(());
    }
    Err(format!("short MGMT write ({written} != {expected} bytes)"))
}

/// Parse `mgmt_rp_read_info` returning `(bdaddr, current_settings)`.
pub fn parse_read_info(data: &[u8]) -> Result<(BdAddr, u32), String> {
    // bdaddr(6) + version(1) + manuf(2) + supported_settings(4) + current_settings(4) = 17 B min.
    if data.len() < 17 {
        return Err(format!(
            "READ_INFO reply too short ({} < 17 bytes)",
            data.len()
        ));
    }
    let addr_le: [u8; 6] = data[0..6].try_into().unwrap();
    let current_settings = u32::from_le_bytes(data[13..17].try_into().unwrap());
    Ok((BdAddr::from_wire_le(addr_le), current_settings))
}

/// Ensure controller `index` is configured with `target` as its public BD_ADDR.
///
/// Returns `Ok(true)` if the address was updated or `Ok(false)` if already matching `target`.
pub fn ensure_public_address(
    index: u16,
    target: BdAddr,
    timeout: Duration,
) -> Result<bool, String> {
    #[cfg(target_os = "linux")]
    {
        let mut sock = LinuxMgmtSocket::open()?;
        sock.ensure_public_address(index, target, timeout)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (index, target, timeout);
        Err("AF_BLUETOOTH MGMT control socket requires Linux".to_string())
    }
}

#[cfg(target_os = "linux")]
const MAX_EVENT_FRAME_BYTES: usize = 512;

#[cfg(target_os = "linux")]
#[repr(C)]
struct SockAddrHci {
    hci_family: u16,
    hci_dev: u16,
    hci_channel: u16,
}

#[cfg(target_os = "linux")]
struct LinuxMgmtSocket {
    fd: libc::c_int,
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControllerProbe {
    Configured { addr: BdAddr, powered: bool },
    Unconfigured,
    Absent,
}

#[cfg(target_os = "linux")]
struct CmdReply {
    status: u8,
    data: Vec<u8>,
    saw_index_added: bool,
}

#[cfg(target_os = "linux")]
impl LinuxMgmtSocket {
    fn open() -> Result<Self, String> {
        // SAFETY: Standard Linux `AF_BLUETOOTH`/`BTPROTO_HCI` socket syscall with valid constants.
        let fd = unsafe {
            libc::socket(
                AF_BLUETOOTH,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                BTPROTO_HCI,
            )
        };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!(
                "socket(AF_BLUETOOTH, SOCK_RAW, BTPROTO_HCI) failed: {err}"
            ));
        }
        let addr = SockAddrHci {
            hci_family: AF_BLUETOOTH as u16,
            hci_dev: HCI_DEV_NONE,
            hci_channel: HCI_CHANNEL_CONTROL,
        };
        // SAFETY: `fd` is open and `addr` is a valid `#[repr(C)] sockaddr_hci` of exact size.
        let rc = unsafe {
            libc::bind(
                fd,
                (&raw const addr).cast::<libc::sockaddr>(),
                std::mem::size_of::<SockAddrHci>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            // SAFETY: `fd` is exclusively owned here and closed before returning error.
            unsafe {
                libc::close(fd);
            }
            return Err(format!("bind(HCI_CHANNEL_CONTROL) failed: {err}"));
        }
        Ok(Self { fd })
    }

    fn send_cmd(&mut self, opcode: u16, index: u16, params: &[u8]) -> Result<(), String> {
        let pkt = encode_mgmt_cmd(opcode, index, params)?;
        loop {
            // SAFETY: `self.fd` is live and `pkt` is a valid initialized byte buffer.
            let n = unsafe { libc::write(self.fd, pkt.as_ptr().cast::<libc::c_void>(), pkt.len()) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(format!(
                    "write(MGMT opcode=0x{opcode:04x} index={index}) failed: {err}"
                ));
            }
            return validate_mgmt_write_len(n, pkt.len());
        }
    }

    fn recv_frame(&mut self, timeout: Duration) -> Result<Option<MgmtFrame>, String> {
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; MAX_EVENT_FRAME_BYTES];

        loop {
            let now = Instant::now();
            let rem_ms: libc::c_int = if now >= deadline {
                0
            } else {
                let ms = deadline.saturating_duration_since(now).as_millis();
                ms.min(libc::c_int::MAX as u128) as libc::c_int
            };

            let mut pfd = libc::pollfd {
                fd: self.fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `pfd` is a valid stack `pollfd` slice of length 1.
            let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms) };
            if rc == 0 {
                return Ok(None);
            }
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(format!("poll(MGMT) failed: {err}"));
            }
            if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                return Err(format!(
                    "MGMT socket poll error revents=0x{:x}",
                    pfd.revents
                ));
            }

            // SAFETY: `self.fd` is live and `buf` is a writable stack buffer of `buf.len()` bytes.
            let n =
                unsafe { libc::read(self.fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if matches!(err.raw_os_error(), Some(libc::EINTR) | Some(libc::EAGAIN)) {
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                    continue;
                }
                return Err(format!("read(MGMT) failed: {err}"));
            }

            return decode_mgmt_frame(&buf[..n as usize]).map(Some);
        }
    }

    fn transact(
        &mut self,
        index: u16,
        opcode: u16,
        params: &[u8],
        deadline: Instant,
    ) -> Result<CmdReply, String> {
        self.send_cmd(opcode, index, params)?;
        let mut saw_index_added = false;

        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            let Some(frame) = self.recv_frame(rem)? else {
                return Err(format!(
                    "timed out waiting for MGMT reply to opcode 0x{opcode:04x} on hci{index}"
                ));
            };

            if frame.event == MGMT_EV_INDEX_ADDED && frame.index == index {
                saw_index_added = true;
                continue;
            }
            if frame.index != index {
                continue;
            }
            if matches!(frame.event, MGMT_EV_CMD_COMPLETE | MGMT_EV_CMD_STATUS) {
                if frame.params.len() < 3 {
                    return Err(format!(
                        "short MGMT command reply ({} bytes)",
                        frame.params.len()
                    ));
                }
                let cmd_op = u16::from_le_bytes([frame.params[0], frame.params[1]]);
                if cmd_op != opcode {
                    continue;
                }
                let data = if frame.event == MGMT_EV_CMD_COMPLETE {
                    frame.params[3..].to_vec()
                } else {
                    Vec::new()
                };
                return Ok(CmdReply {
                    status: frame.params[2],
                    data,
                    saw_index_added,
                });
            }
        }
    }

    fn probe_controller_once(
        &mut self,
        index: u16,
        deadline: Instant,
    ) -> Result<ControllerProbe, String> {
        let info_rsp = self.transact(index, MGMT_OP_READ_INFO, &[], deadline)?;
        match info_rsp.status {
            MGMT_STATUS_SUCCESS => {
                let (addr, current_settings) = parse_read_info(&info_rsp.data)?;
                Ok(ControllerProbe::Configured {
                    addr,
                    powered: (current_settings & MGMT_SETTING_POWERED) != 0,
                })
            }
            MGMT_STATUS_INVALID_INDEX => {
                let cfg_rsp = self.transact(index, MGMT_OP_READ_CONFIG_INFO, &[], deadline)?;
                match cfg_rsp.status {
                    MGMT_STATUS_SUCCESS => Ok(ControllerProbe::Unconfigured),
                    MGMT_STATUS_INVALID_INDEX => Ok(ControllerProbe::Absent),
                    other => Err(format!(
                        "MGMT READ_CONFIG_INFO failed with status 0x{other:02x}"
                    )),
                }
            }
            other => Err(format!("MGMT READ_INFO failed with status 0x{other:02x}")),
        }
    }

    fn wait_for_controller(
        &mut self,
        index: u16,
        deadline: Instant,
        timeout: Duration,
    ) -> Result<ControllerProbe, String> {
        loop {
            let probe = self.probe_controller_once(index, deadline)?;
            if probe != ControllerProbe::Absent {
                return Ok(probe);
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(format!(
                    "hci{index} did not appear within {} ms",
                    timeout.as_millis()
                ));
            }
            let _ = self.recv_frame(rem.min(Duration::from_millis(250)))?;
        }
    }

    fn set_powered(&mut self, index: u16, powered: bool, deadline: Instant) -> Result<(), String> {
        let rsp = self.transact(index, MGMT_OP_SET_POWERED, &[u8::from(powered)], deadline)?;
        if rsp.status != MGMT_STATUS_SUCCESS {
            return Err(format!(
                "MGMT SET_POWERED({powered}) failed with status 0x{:02x}",
                rsp.status
            ));
        }
        Ok(())
    }

    fn ensure_public_address(
        &mut self,
        index: u16,
        target: BdAddr,
        timeout: Duration,
    ) -> Result<bool, String> {
        let deadline = Instant::now() + timeout;
        match self.wait_for_controller(index, deadline, timeout)? {
            ControllerProbe::Configured { addr, powered } => {
                if addr == target {
                    return Ok(false);
                }
                if !powered {
                    // Defeat Linux 7.3.7's 2 s post-HCI_SETUP HCI_AUTO_OFF wedge by cycling
                    // power on -> off before SET_PUBLIC_ADDRESS.
                    self.set_powered(index, true, deadline)?;
                }
                self.set_powered(index, false, deadline)?;
            }
            ControllerProbe::Unconfigured => {}
            ControllerProbe::Absent => return Err(format!("hci{index} not found")),
        }

        let wire = target.to_wire_le();
        let mut set_rsp = self.transact(index, MGMT_OP_SET_PUBLIC_ADDRESS, &wire, deadline)?;
        if set_rsp.status == MGMT_STATUS_REJECTED {
            let _ = self.transact(index, MGMT_OP_SET_POWERED, &[1], deadline)?;
            let off_rsp = self.transact(index, MGMT_OP_SET_POWERED, &[0], deadline)?;
            if off_rsp.status != MGMT_STATUS_SUCCESS && off_rsp.status != MGMT_STATUS_INVALID_INDEX
            {
                return Err(format!(
                    "MGMT SET_POWERED(0) retry failed with status 0x{:02x}",
                    off_rsp.status
                ));
            }
            set_rsp = self.transact(index, MGMT_OP_SET_PUBLIC_ADDRESS, &wire, deadline)?;
        }
        if set_rsp.status != MGMT_STATUS_SUCCESS {
            return Err(format!(
                "MGMT SET_PUBLIC_ADDRESS failed with status 0x{:02x}",
                set_rsp.status
            ));
        }

        let mut saw_index_added = set_rsp.saw_index_added;
        loop {
            let info_rsp = self.transact(index, MGMT_OP_READ_INFO, &[], deadline)?;
            saw_index_added |= info_rsp.saw_index_added;
            match info_rsp.status {
                MGMT_STATUS_SUCCESS => {
                    let (actual, _) = parse_read_info(&info_rsp.data)?;
                    if actual != target {
                        return Err(format!(
                            "controller reported BD_ADDR {actual} after setting {target}"
                        ));
                    }
                    return Ok(true);
                }
                MGMT_STATUS_INVALID_INDEX => {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(format!(
                            "hci{index} did not finish configuring BD_ADDR {target} within {} ms",
                            timeout.as_millis()
                        ));
                    }
                    if !saw_index_added {
                        if let Some(frame) = self.recv_frame(rem.min(Duration::from_millis(250)))?
                            && frame.event == MGMT_EV_INDEX_ADDED
                            && frame.index == index
                        {
                            saw_index_added = true;
                        }
                    } else {
                        let _ = self.recv_frame(rem.min(Duration::from_millis(20)))?;
                        saw_index_added = false;
                    }
                }
                other => {
                    return Err(format!(
                        "MGMT READ_INFO confirm failed with status 0x{other:02x}"
                    ));
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for LinuxMgmtSocket {
    fn drop(&mut self) {
        // SAFETY: `self.fd` is owned solely by `LinuxMgmtSocket` and closed once on drop.
        unsafe {
            libc::close(self.fd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bdaddr_parse_wire_order_and_mgmt_framing() {
        let addr = BdAddr::parse("70:77:81:aa:bb:cc").expect("valid MAC");
        assert_eq!(addr.to_string(), "70:77:81:AA:BB:CC");
        assert_eq!(addr.to_wire_le(), [0xCC, 0xBB, 0xAA, 0x81, 0x77, 0x70]);
        assert_eq!(BdAddr::from_wire_le(addr.to_wire_le()), addr);

        for bad in [
            "00:00:00:00:00:00",
            "70:77:81:AA:BB",
            "70:77:81:AA:BB:CC:DD",
            "70-77-81-AA-BB-CC",
            "ZZ:77:81:AA:BB:CC",
            "",
        ] {
            assert!(BdAddr::parse(bad).is_err(), "expected err for {bad:?}");
        }

        let pkt = encode_mgmt_cmd(MGMT_OP_SET_PUBLIC_ADDRESS, 0, &addr.to_wire_le()).unwrap();
        assert_eq!(pkt.len(), 12);
        assert_eq!(&pkt[0..6], &[0x39, 0x00, 0x00, 0x00, 0x06, 0x00]);
        assert_eq!(&pkt[6..12], &[0xCC, 0xBB, 0xAA, 0x81, 0x77, 0x70]);

        let raw_ev = [0x01, 0x00, 0x00, 0x00, 0x03, 0x00, 0x39, 0x00, 0x00];
        let frame = decode_mgmt_frame(&raw_ev).unwrap();
        assert_eq!(frame.event, MGMT_EV_CMD_COMPLETE);
        assert_eq!(frame.index, 0);
        assert_eq!(frame.params, vec![0x39, 0x00, 0x00]);
        assert!(decode_mgmt_frame(&raw_ev[..5]).is_err());

        // Linux hci_sock.c:hci_mgmt_cmd() returns 0 on early mgmt_cmd_status() and skb->len normally.
        assert!(validate_mgmt_write_len(0, 6).is_ok());
        assert!(validate_mgmt_write_len(6, 6).is_ok());
        assert!(validate_mgmt_write_len(12, 12).is_ok());
        assert!(validate_mgmt_write_len(3, 6).is_err());
        assert!(validate_mgmt_write_len(-1, 6).is_err());

        let mut info = Vec::with_capacity(17);
        info.extend_from_slice(&addr.to_wire_le());
        info.push(0x06);
        info.extend_from_slice(&0x000du16.to_le_bytes());
        info.extend_from_slice(&0x07u32.to_le_bytes());
        info.extend_from_slice(&MGMT_SETTING_POWERED.to_le_bytes());
        assert_eq!(
            parse_read_info(&info).unwrap(),
            (addr, MGMT_SETTING_POWERED)
        );
        assert!(parse_read_info(&info[..16]).is_err());
    }
}
