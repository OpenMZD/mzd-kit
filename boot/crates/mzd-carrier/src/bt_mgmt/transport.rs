// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux `AF_BLUETOOTH` MGMT socket transport and deterministic mock transport.

#[cfg(target_os = "linux")]
use super::{
    AF_BLUETOOTH, BTPROTO_HCI, HCI_CHANNEL_CONTROL, HCI_DEV_NONE, decode_mgmt_frame,
    validate_mgmt_write_len,
};
use super::{
    BdAddr, BtMgmtError, MGMT_EV_CMD_COMPLETE, MGMT_EV_CMD_STATUS, MgmtFrame, MgmtTransport,
    encode_mgmt_cmd,
};
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

/// Maximum MGMT event buffer read from the kernel (fits `READ_INFO` 280 B + headroom).
#[cfg(target_os = "linux")]
const MAX_EVENT_FRAME_BYTES: usize = 512;

/// Real Linux `AF_BLUETOOTH` `HCI_CHANNEL_CONTROL` non-blocking MGMT socket.
#[cfg(target_os = "linux")]
pub struct LinuxMgmtSocket {
    fd: libc::c_int,
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct SockAddrHci {
    hci_family: u16,
    hci_dev: u16,
    hci_channel: u16,
}

#[cfg(target_os = "linux")]
impl LinuxMgmtSocket {
    /// Open and bind a non-blocking, close-on-exec Bluetooth MGMT control socket.
    pub fn open() -> Result<Self, BtMgmtError> {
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
            return Err(BtMgmtError::Io(format!(
                "socket(AF_BLUETOOTH, SOCK_RAW, BTPROTO_HCI) failed: {err}"
            )));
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
            return Err(BtMgmtError::Io(format!(
                "bind(HCI_CHANNEL_CONTROL) failed: {err}"
            )));
        }

        Ok(Self { fd })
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

#[cfg(target_os = "linux")]
impl MgmtTransport for LinuxMgmtSocket {
    fn send_cmd(&mut self, opcode: u16, index: u16, params: &[u8]) -> Result<(), BtMgmtError> {
        let pkt = encode_mgmt_cmd(opcode, index, params)?;
        loop {
            // SAFETY: `self.fd` is live and `pkt` is a valid initialized byte buffer.
            let n = unsafe { libc::write(self.fd, pkt.as_ptr().cast::<libc::c_void>(), pkt.len()) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(BtMgmtError::Io(format!(
                    "write(MGMT opcode=0x{opcode:04x} index={index}) failed: {err}"
                )));
            }
            return validate_mgmt_write_len(n, pkt.len());
        }
    }

    fn recv_frame(&mut self, timeout: Duration) -> Result<Option<MgmtFrame>, BtMgmtError> {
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
                return Err(BtMgmtError::Io(format!("poll(MGMT) failed: {err}")));
            }
            if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                return Err(BtMgmtError::Io(format!(
                    "MGMT socket poll error revents=0x{:x}",
                    pfd.revents
                )));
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
                return Err(BtMgmtError::Io(format!("read(MGMT) failed: {err}")));
            }

            return decode_mgmt_frame(&buf[..n as usize]).map(Some);
        }
    }
}

/// Open the native Bluetooth MGMT transport (Linux only).
pub fn open_native_mgmt() -> Result<Box<dyn MgmtTransport>, BtMgmtError> {
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(LinuxMgmtSocket::open()?))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(BtMgmtError::UnsupportedHost(
            "AF_BLUETOOTH MGMT control socket requires Linux".to_string(),
        ))
    }
}

/// Deterministic mock MGMT transport for exhaustive unit & state-machine tests.
#[derive(Debug, Default)]
pub struct MockMgmtTransport {
    pub sent: Vec<(u16, u16, Vec<u8>)>,
    pub rx: std::collections::VecDeque<Option<MgmtFrame>>,
}

impl MockMgmtTransport {
    pub fn push_cmd_complete(&mut self, index: u16, opcode: u16, status: u8, data: &[u8]) {
        let mut params = Vec::with_capacity(3 + data.len());
        params.extend_from_slice(&opcode.to_le_bytes());
        params.push(status);
        params.extend_from_slice(data);
        self.rx.push_back(Some(MgmtFrame {
            event: MGMT_EV_CMD_COMPLETE,
            index,
            params,
        }));
    }

    pub fn push_cmd_status(&mut self, index: u16, opcode: u16, status: u8) {
        let mut params = Vec::with_capacity(3);
        params.extend_from_slice(&opcode.to_le_bytes());
        params.push(status);
        self.rx.push_back(Some(MgmtFrame {
            event: MGMT_EV_CMD_STATUS,
            index,
            params,
        }));
    }

    pub fn push_event(&mut self, event: u16, index: u16, params: &[u8]) {
        self.rx.push_back(Some(MgmtFrame {
            event,
            index,
            params: params.to_vec(),
        }));
    }

    pub fn push_timeout(&mut self) {
        self.rx.push_back(None);
    }

    /// Build a canonical 17-byte `READ_INFO` reply payload.
    pub fn read_info_payload(addr: BdAddr, supported: u32, current: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(17);
        out.extend_from_slice(&addr.to_wire_le());
        out.push(0x06); // Bluetooth 4.0 (WL1285Q)
        out.extend_from_slice(&0x000du16.to_le_bytes()); // Texas Instruments Inc.
        out.extend_from_slice(&supported.to_le_bytes());
        out.extend_from_slice(&current.to_le_bytes());
        out
    }

    /// Build a canonical 10-byte `READ_CONFIG_INFO` reply payload.
    pub fn read_config_info_payload(supported_opts: u32, missing_opts: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(10);
        out.extend_from_slice(&0x000du16.to_le_bytes()); // TI
        out.extend_from_slice(&supported_opts.to_le_bytes());
        out.extend_from_slice(&missing_opts.to_le_bytes());
        out
    }
}

impl MgmtTransport for MockMgmtTransport {
    fn send_cmd(&mut self, opcode: u16, index: u16, params: &[u8]) -> Result<(), BtMgmtError> {
        // Exercise wire encoder validation on every mock command too.
        let _ = encode_mgmt_cmd(opcode, index, params)?;
        self.sent.push((opcode, index, params.to_vec()));
        Ok(())
    }

    fn recv_frame(&mut self, _timeout: Duration) -> Result<Option<MgmtFrame>, BtMgmtError> {
        Ok(self.rx.pop_front().flatten())
    }
}
