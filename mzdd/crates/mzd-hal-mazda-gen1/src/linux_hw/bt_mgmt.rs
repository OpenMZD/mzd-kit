// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux Bluetooth Management (MGMT) `AF_BLUETOOTH` control socket client for enforcing the
//! Audio Service Class bit (`0x200408`) without fake A2DP/HFP profiles.

use std::io;
use std::time::Duration;

/// Linux Bluetooth Management (MGMT) UAPI constants (`include/net/bluetooth/{mgmt.h,hci_sock.h}`).
const BT_AF_BLUETOOTH: libc::c_int = 31;
const BT_PROTO_HCI: libc::c_int = 1;
const BT_HCI_DEV_NONE: u16 = 0xffff;
const BT_HCI_CHANNEL_CONTROL: u16 = 3;
pub(super) const BT_MGMT_HDR_SIZE: usize = 6;
pub(super) const BT_MGMT_OP_ADD_UUID: u16 = 0x0010;
pub(super) const BT_MGMT_OP_REMOVE_UUID: u16 = 0x0011;
pub(super) const BT_MGMT_EV_CMD_COMPLETE: u16 = 0x0001;
pub(super) const BT_MGMT_EV_CMD_STATUS: u16 = 0x0002;
pub(super) const BT_MGMT_STATUS_SUCCESS: u8 = 0x00;
pub(super) const BT_MGMT_STATUS_INVALID_PARAMS: u8 = 0x0d;
/// Bluetooth SIG PnP Information UUID (`00001200-0000-1000-8000-00805f9b34fb`) in 16-byte
/// little-endian MGMT wire order (matching BlueZ `htob128` & Linux `net/bluetooth/mgmt.c`).
pub(super) const BT_UUID_PNP_INFO_LE: [u8; 16] = [
    0xfb, 0x34, 0x9b, 0x5f, 0x80, 0x00, 0x00, 0x80, 0x00, 0x10, 0x00, 0x00, 0x00, 0x12, 0x00, 0x00,
];
/// Service Class hint bit for Audio (`0x20` -> bit 21 / `0x200000` in 24-bit Class of Device).
pub(super) const BT_COD_SVC_HINT_AUDIO: u8 = 0x20;

/// Encode a Linux Bluetooth MGMT command frame (`opcode: u16 LE, index: u16 LE, len: u16 LE, params`).
pub(super) fn encode_bt_mgmt_cmd(opcode: u16, hci_index: u16, params: &[u8]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(BT_MGMT_HDR_SIZE + params.len());
    pkt.extend_from_slice(&opcode.to_le_bytes());
    pkt.extend_from_slice(&hci_index.to_le_bytes());
    pkt.extend_from_slice(&(params.len() as u16).to_le_bytes());
    pkt.extend_from_slice(params);
    pkt
}

/// Encode `struct mgmt_cp_add_uuid` (16-byte LE UUID + `svc_hint: u8`) for `MGMT_OP_ADD_UUID (0x0010)`.
pub(super) fn encode_mgmt_add_uuid_params(uuid_le: &[u8; 16], svc_hint: u8) -> [u8; 17] {
    let mut out = [0u8; 17];
    out[..16].copy_from_slice(uuid_le);
    out[16] = svc_hint;
    out
}

/// Decoded Linux Bluetooth MGMT event frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BtMgmtEventFrame {
    pub(super) event: u16,
    pub(super) index: u16,
    pub(super) params: Vec<u8>,
}

/// Decode a raw Linux Bluetooth MGMT event frame.
pub(super) fn decode_bt_mgmt_event(raw: &[u8]) -> Result<BtMgmtEventFrame, String> {
    if raw.len() < BT_MGMT_HDR_SIZE {
        return Err(format!("short MGMT frame ({} bytes)", raw.len()));
    }
    let event = u16::from_le_bytes([raw[0], raw[1]]);
    let index = u16::from_le_bytes([raw[2], raw[3]]);
    let len = u16::from_le_bytes([raw[4], raw[5]]) as usize;
    if raw.len() < BT_MGMT_HDR_SIZE + len {
        return Err(format!(
            "truncated MGMT event 0x{event:04x}: expected {len} param bytes, got {}",
            raw.len() - BT_MGMT_HDR_SIZE
        ));
    }
    Ok(BtMgmtEventFrame {
        event,
        index,
        params: raw[BT_MGMT_HDR_SIZE..BT_MGMT_HDR_SIZE + len].to_vec(),
    })
}

/// Match a `CMD_COMPLETE` or `CMD_STATUS` MGMT reply for `(expected_index, expected_opcode)`.
pub(super) fn match_mgmt_cmd_reply(
    frame: &BtMgmtEventFrame,
    expected_index: u16,
    expected_opcode: u16,
) -> Option<(u8, &[u8])> {
    if frame.index != expected_index || frame.params.len() < 3 {
        return None;
    }
    let op = u16::from_le_bytes([frame.params[0], frame.params[1]]);
    if op != expected_opcode {
        return None;
    }
    match frame.event {
        BT_MGMT_EV_CMD_COMPLETE => Some((frame.params[2], &frame.params[3..])),
        BT_MGMT_EV_CMD_STATUS => Some((frame.params[2], &[])),
        _ => None,
    }
}

pub(super) fn check_remove_uuid_status(status: u8) -> Result<(), String> {
    if status == BT_MGMT_STATUS_SUCCESS || status == BT_MGMT_STATUS_INVALID_PARAMS {
        Ok(())
    } else {
        Err(format!(
            "MGMT_OP_REMOVE_UUID(0x1200) unexpected status=0x{status:02x}"
        ))
    }
}

pub(super) fn parse_add_uuid_audio_cod(status: u8, payload: &[u8]) -> Result<u32, String> {
    if status != BT_MGMT_STATUS_SUCCESS {
        return Err(format!(
            "MGMT_OP_ADD_UUID(0x1200, svc_hint=0x20) failed status=0x{status:02x}"
        ));
    }
    if payload.len() < 3 {
        return Err(format!(
            "MGMT_OP_ADD_UUID(0x1200) short dev_class payload ({} bytes)",
            payload.len()
        ));
    }
    let cod = ((payload[2] as u32) << 16) | ((payload[1] as u32) << 8) | (payload[0] as u32);
    if (payload[2] & BT_COD_SVC_HINT_AUDIO) == 0 {
        return Err(format!(
            "MGMT_OP_ADD_UUID(0x1200) returned CoD 0x{cod:06x} missing Audio service bit 0x200000"
        ));
    }
    Ok(cod)
}

#[repr(C)]
struct SockAddrHci {
    hci_family: u16,
    hci_dev: u16,
    hci_channel: u16,
}

struct LinuxBtMgmtSocket {
    fd: libc::c_int,
}

impl LinuxBtMgmtSocket {
    fn open() -> Result<Self, String> {
        let fd = unsafe {
            libc::socket(
                BT_AF_BLUETOOTH,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                BT_PROTO_HCI,
            )
        };
        if fd < 0 {
            return Err(format!(
                "socket(AF_BLUETOOTH) failed: {}",
                io::Error::last_os_error()
            ));
        }
        let addr = SockAddrHci {
            hci_family: BT_AF_BLUETOOTH as u16,
            hci_dev: BT_HCI_DEV_NONE,
            hci_channel: BT_HCI_CHANNEL_CONTROL,
        };
        let rc = unsafe {
            libc::bind(
                fd,
                (&addr as *const SockAddrHci).cast::<libc::sockaddr>(),
                std::mem::size_of::<SockAddrHci>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(format!("bind(HCI_CHANNEL_CONTROL) failed: {err}"));
        }
        Ok(Self { fd })
    }

    fn send_cmd(&mut self, opcode: u16, hci_index: u16, params: &[u8]) -> Result<(), String> {
        let pkt = encode_bt_mgmt_cmd(opcode, hci_index, params);
        let written =
            unsafe { libc::write(self.fd, pkt.as_ptr().cast::<libc::c_void>(), pkt.len()) };
        if written < 0 {
            return Err(format!(
                "MGMT write(0x{opcode:04x}) failed: {}",
                io::Error::last_os_error()
            ));
        }
        // Linux `hci_mgmt_cmd()` returns either `pkt.len()` OR `0` when early-queueing CMD_STATUS.
        if written == 0 || (written as usize) == pkt.len() {
            Ok(())
        } else {
            Err(format!(
                "short MGMT write ({written} != {} bytes)",
                pkt.len()
            ))
        }
    }

    fn recv_event(&mut self, timeout: Duration) -> Result<Option<BtMgmtEventFrame>, String> {
        let mut pfd = libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
        let pr = unsafe { libc::poll(&mut pfd, 1, ms) };
        if pr < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                return Ok(None);
            }
            return Err(format!("MGMT poll failed: {err}"));
        }
        if pr == 0 {
            return Ok(None);
        }
        let mut buf = [0u8; 512];
        let n = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EAGAIN) || err.raw_os_error() == Some(libc::EINTR) {
                return Ok(None);
            }
            return Err(format!("MGMT read failed: {err}"));
        }
        decode_bt_mgmt_event(&buf[..n as usize]).map(Some)
    }

    fn wait_cmd_reply(
        &mut self,
        expected_index: u16,
        expected_opcode: u16,
        timeout: Duration,
    ) -> Result<(u8, Vec<u8>), String> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let now = std::time::Instant::now();
            if now >= deadline {
                return Err(format!(
                    "timeout waiting for MGMT opcode 0x{expected_opcode:04x} reply on hci{expected_index}"
                ));
            }
            let remain = deadline.saturating_duration_since(now);
            let Some(frame) = self.recv_event(remain)? else {
                continue;
            };
            if let Some((status, payload)) =
                match_mgmt_cmd_reply(&frame, expected_index, expected_opcode)
            {
                return Ok((status, payload.to_vec()));
            }
        }
    }
}

impl Drop for LinuxBtMgmtSocket {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe { libc::close(self.fd) };
        }
    }
}

/// Apply the Bluetooth Audio Service Class bit (`0x20` -> `0x00200408` Hands-Free Audio CoD)
/// on `hci<hci_index>` via Linux MGMT `MGMT_OP_REMOVE_UUID (0x0011)` + `MGMT_OP_ADD_UUID (0x0010)`
/// on the standard BlueZ PnP Information UUID (`0x1200`), zero fake A2DP/HFP profiles.
///
/// Linux `net/bluetooth/mgmt.c:update_class()` computes `dev_class[2]` solely by OR'ing
/// `uuid->svc_hint` across registered UUIDs (ignoring the top byte of `Class = 0x200408` in
/// `/etc/bluetooth/main.conf`). Re-registering `0x1200` with `svc_hint = 0x20` after `bluetoothd`
/// finishes adapter startup permanently sets bit 21 (Audio) -> `0x200408` for instant iOS BT
/// Settings discovery.
pub fn ensure_bt_audio_service_class(hci_index: u16) -> Result<u32, String> {
    let mut sock = LinuxBtMgmtSocket::open()?;
    let timeout = Duration::from_millis(500);
    sock.send_cmd(BT_MGMT_OP_REMOVE_UUID, hci_index, &BT_UUID_PNP_INFO_LE)?;
    let (rm_status, _) = sock.wait_cmd_reply(hci_index, BT_MGMT_OP_REMOVE_UUID, timeout)?;
    check_remove_uuid_status(rm_status)?;

    let add_params = encode_mgmt_add_uuid_params(&BT_UUID_PNP_INFO_LE, BT_COD_SVC_HINT_AUDIO);
    sock.send_cmd(BT_MGMT_OP_ADD_UUID, hci_index, &add_params)?;
    let (add_status, payload) = sock.wait_cmd_reply(hci_index, BT_MGMT_OP_ADD_UUID, timeout)?;
    parse_add_uuid_audio_cod(add_status, &payload)
}

/// Extract numeric HCI adapter index from a BlueZ object path (e.g. `"/org/bluez/hci0"` -> `0`).
pub fn hci_index_from_adapter_path(adapter_path: &str) -> u16 {
    adapter_path
        .rsplit('/')
        .next()
        .and_then(|seg| seg.strip_prefix("hci"))
        .and_then(|num| num.parse::<u16>().ok())
        .unwrap_or(0)
}
